//! Token attribute interfaces and implementations ported from
//! `org.apache.lucene.analysis.tokenattributes`.
//!
//! These attributes carry per-token metadata through the analysis pipeline.
//! Every implementation satisfies [`AttributeImpl`]
//! so it can be stored in an [`AttributeSource`](crate::util::attribute::AttributeSource).

#![deny(unsafe_code)]

use std::any::{Any, TypeId};
use std::borrow::Cow;
use std::fmt::{self, Debug, Formatter, Write};
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, OnceLock, PoisonError};

use crate::util::attribute::{
    cast_target, throw_class_cast, Attribute, AttributeImpl, AttributeReflector,
};
use crate::util::byte_block_pool::hash_bytes;
use crate::util::{ArrayUtil, BytesRef, BytesRefBuilder, UnicodeUtil};

/// Produces a lazily-initialized `&'static [TypeId]`, computing the `TypeId`s
/// at runtime because `TypeId::of` is not a `const fn` at the crate's MSRV
/// (1.89).
macro_rules! static_type_ids {
    ($($ty:ty),* $(,)?) => {{
        static IDS: OnceLock<&'static [TypeId]> = OnceLock::new();
        IDS.get_or_init(|| {
            let ids = vec![$(TypeId::of::<$ty>()),*];
            Box::leak(ids.into_boxed_slice())
        })
    }};
}

/// Reports whether `a` and `b` are the very same attribute instance.
///
/// This is the port of the `this == other` reference comparison every
/// `AttributeImpl` subclass opens its `equals` with; two `&dyn AttributeImpl`
/// designate the same object exactly when their data pointers agree.
fn same_instance(a: &dyn AttributeImpl, b: &dyn AttributeImpl) -> bool {
    std::ptr::eq(
        a.as_any() as *const dyn Any as *const (),
        b.as_any() as *const dyn Any as *const (),
    )
}

/// Returns the hash Java's `String.hashCode()` computes for `s`.
///
/// The `31 * h + c` fold runs over UTF-16 code units in Java; the port folds
/// `char`s, which agree for every code point in the Basic Multilingual Plane.
fn java_string_hash_code(s: &str) -> i32 {
    let mut code: i32 = 0;
    for c in s.chars() {
        code = code.wrapping_mul(31).wrapping_add(c as i32);
    }
    code
}

// -----------------------------------------------------------------------------
// CharTermAttribute
// -----------------------------------------------------------------------------

/// The term text of a token, equivalent to `org.apache.lucene.analysis.tokenattributes.CharTermAttribute`.
///
/// This trait exposes a growable character buffer and append-style builders
/// similar to Java's `CharSequence` / `Appendable` combination.
///
/// The buffer holds UTF-16 code units (`u16`), as Java's `char[]` does: a
/// supplementary character takes two slots, and every index and length of
/// this trait ([`length`](Self::length), [`set_length`](Self::set_length),
/// [`char_at`](Self::char_at), [`sub_sequence`](Self::sub_sequence),
/// [`append_string_range`](Self::append_string_range), the buffer methods)
/// counts UTF-16 units, as Java's do. A lone surrogate is kept in the buffer
/// as Java keeps it, and `UnicodeUtil.UTF16toUTF8` turns it into U+FFFD
/// when the term is encoded.
///
/// **Divergence from Lucene 10.6.1, confined to the `String` results.** A
/// Rust `String` cannot hold a lone surrogate, so the `String`s this trait
/// returns ([`sub_sequence`](Self::sub_sequence), and the term text of
/// `toString()`) replace one with U+FFFD, where a Java `String` keeps it.
/// The buffer, the lengths and the encoded bytes are Java's.
pub trait CharTermAttribute: Attribute {
    /// Copies `length` UTF-16 units from `buffer` starting at `offset` into
    /// the internal term buffer and sets the term length to `length`.
    ///
    /// Equivalent to `copyBuffer(char[], int, int)`.
    fn copy_buffer(&mut self, buffer: &[u16], offset: usize, length: usize);

    /// Returns an immutable view of the internal term buffer (`buffer()`).
    fn buffer(&self) -> &[u16];

    /// Returns a mutable view of the internal term buffer (`buffer()`, which
    /// Java callers edit in place).
    fn buffer_mut(&mut self) -> &mut [u16];

    /// Grows the internal buffer to at least `new_size` UTF-16 units,
    /// preserving existing content, and returns a mutable view.
    ///
    /// Equivalent to `resizeBuffer(int)`.
    fn resize_buffer(&mut self, new_size: usize) -> &mut [u16];

    /// Sets the valid term length, in UTF-16 units.
    ///
    /// # Panics
    ///
    /// Panics if `length` is greater than the current buffer capacity.
    fn set_length(&mut self, length: usize);

    /// Clears the term length to zero.
    fn set_empty(&mut self);

    /// Returns the number of valid UTF-16 units in the term (`length()`).
    fn length(&self) -> usize;

    /// Returns the UTF-16 unit at `index` (`charAt(int)`).
    ///
    /// # Panics
    ///
    /// Panics if `index` is out of bounds.
    fn char_at(&self, index: usize) -> u16;

    /// Returns the UTF-16 units between `start` (inclusive) and `end`
    /// (exclusive) as a new `String` (`subSequence(int, int)`); a lone
    /// surrogate becomes U+FFFD (see the trait docs).
    ///
    /// # Panics
    ///
    /// Panics if the range is invalid.
    fn sub_sequence(&self, start: usize, end: usize) -> String;

    /// Appends the entire string, as UTF-16 units.
    ///
    /// Equivalent to `append(String)`, `append(StringBuilder)` and
    /// `append(CharSequence)`: a Java `null` argument is `None`, which
    /// appends the four characters `null` ("needed for Appendable
    /// compliance", `CharTermAttributeImpl.java:119-120, 168-169, 178-179`).
    fn append_string(&mut self, s: Option<&str>);

    /// Appends the UTF-16 units `start..end` of `s`.
    ///
    /// Equivalent to `append(CharSequence csq, int start, int end)`: a Java
    /// `null` `csq` is `None`, which stands for the string `"null"`
    /// (`CharTermAttributeImpl.java:126-127`); the indices are UTF-16 unit
    /// indices of `s`, as Java's `CharSequence` indices are.
    ///
    /// # Panics
    ///
    /// Panics if the range is invalid.
    fn append_string_range(&mut self, s: Option<&str>, start: usize, end: usize);

    /// Appends a single UTF-16 unit (`append(char)`).
    fn append_char(&mut self, c: u16);

    /// Appends the contents of another `CharTermAttribute`.
    ///
    /// Equivalent to `append(CharTermAttribute)`: a Java `null` argument is
    /// `None`, which appends the four characters `null`
    /// (`CharTermAttributeImpl.java:188-189`).
    fn append_char_term_attribute(&mut self, term_att: Option<&dyn CharTermAttribute>);

    /// Appends the units `start..end` of the term of `csq`.
    ///
    /// Equivalent to `CharTermAttributeImpl.append(CharSequence csq, int
    /// start, int end)` (`CharTermAttributeImpl.java:125-154`) for a `csq`
    /// that is a `CharTermAttribute`: `Objects.checkFromToIndex(start, end,
    /// csq.length())`, then the range is copied out of `csq.buffer()` (Java's
    /// `System.arraycopy` branch); for a range of at most four units Java
    /// copies the same units one `csq.charAt` at a time. The other
    /// `CharSequence` kinds Java accepts are Rust strings here, appended by
    /// [`append_string_range`](Self::append_string_range).
    ///
    /// # Panics
    ///
    /// Panics when the range is outside the term of `csq`, with the message
    /// of the JDK's `IndexOutOfBoundsException`, `Range [start, end) out of
    /// bounds for length n`.
    fn append_char_term_attribute_range(
        &mut self,
        csq: &dyn CharTermAttribute,
        start: usize,
        end: usize,
    ) {
        let csq_length = csq.length();
        if !(start <= end && end <= csq_length) {
            throw_index_out_of_bounds(&format!(
                "Range [{}, {}) out of bounds for length {}",
                start as i32, end as i32, csq_length as i32
            ));
        }
        let len = end - start;
        if len == 0 {
            return;
        }
        let term_length = self.length();
        self.resize_buffer(term_length + len)[term_length..term_length + len]
            .copy_from_slice(&csq.buffer()[start..end]);
        self.set_length(term_length + len);
    }

    /// The term as a `String`: Java's `toString()`, `new String(termBuffer,
    /// 0, termLength)` (`CharTermAttributeImpl.java:252-254`); a lone
    /// surrogate becomes U+FFFD (see the trait docs).
    fn term_string(&self) -> String {
        String::from_utf16_lossy(&self.buffer()[..self.length()])
    }
}

/// Port of `org.apache.lucene.analysis.tokenattributes.CharTermAttributeImpl`.
///
/// Default implementation of [`CharTermAttribute`], also implementing
/// [`TermToBytesRefAttribute`].
pub struct CharTermAttributeImpl {
    term_buffer: Vec<u16>,
    term_length: usize,
    /// Java's `private BytesRefBuilder builder`, which `getBytesRef()` refills
    /// for every term (`CharTermAttributeImpl.java:39,92-95`) so that its
    /// buffer is reused across terms. `getBytesRef()` takes `&self` here, so
    /// the builder sits behind a lock (an attribute must be `Sync`); nothing
    /// else holds it, so the lock is never contended within one token stream.
    builder: Mutex<BytesRefBuilder>,
}

const MIN_BUFFER_SIZE: usize = 10;

/// `Character.BYTES`, the size `ArrayUtil.oversize` is given for a `char[]`.
const CHAR_BYTES: usize = 2;

impl CharTermAttributeImpl {
    /// Creates an empty attribute with an oversized initial buffer.
    pub fn new() -> Self {
        let min_size = ArrayUtil::oversize(MIN_BUFFER_SIZE, CHAR_BYTES);
        Self {
            term_buffer: vec![0u16; min_size],
            term_length: 0,
            builder: Mutex::new(BytesRefBuilder::new()),
        }
    }

    fn term(&self) -> String {
        String::from_utf16_lossy(&self.term_buffer[..self.term_length])
    }

    fn grow_term_buffer(&mut self, new_size: usize) {
        if self.term_buffer.len() < new_size {
            self.term_buffer = vec![0u16; ArrayUtil::oversize(new_size, CHAR_BYTES)];
        }
    }

    /// Appends the four characters of `null`.
    ///
    /// Java's `Appendable` contract says a null `CharSequence` appends the
    /// string `"null"`, and every `append` overload routes a null argument
    /// here: [`append_string`](CharTermAttribute::append_string) and
    /// [`append_char_term_attribute`](CharTermAttribute::append_char_term_attribute)
    /// with `None`.
    ///
    /// Equivalent to the private
    /// `org.apache.lucene.analysis.tokenattributes.CharTermAttributeImpl#appendNull`.
    pub fn append_null(&mut self) {
        let start_len = self.term_length;
        {
            let buf = self.resize_buffer(start_len + 4);
            buf[start_len] = b'n' as u16;
            buf[start_len + 1] = b'u' as u16;
            buf[start_len + 2] = b'l' as u16;
            buf[start_len + 3] = b'l' as u16;
        }
        self.term_length += 4;
    }
}

impl Default for CharTermAttributeImpl {
    fn default() -> Self {
        Self::new()
    }
}

impl Attribute for CharTermAttributeImpl {}

impl CharTermAttribute for CharTermAttributeImpl {
    // PERF (rmp #691, F22-5-1): forced inline into the standard tokenizer's
    // per-token step (`StandardTokenizerImpl.getText` -> `copyBuffer`), as
    // the JIT inlines it.
    #[inline(always)]
    fn copy_buffer(&mut self, buffer: &[u16], offset: usize, length: usize) {
        assert!(
            offset + length <= buffer.len(),
            "source buffer range out of bounds: offset={offset}, length={length}, buffer.len()={}",
            buffer.len()
        );
        self.grow_term_buffer(length);
        self.term_buffer[..length].copy_from_slice(&buffer[offset..offset + length]);
        self.term_length = length;
    }

    fn buffer(&self) -> &[u16] {
        &self.term_buffer
    }

    fn buffer_mut(&mut self) -> &mut [u16] {
        &mut self.term_buffer
    }

    fn resize_buffer(&mut self, new_size: usize) -> &mut [u16] {
        if self.term_buffer.len() < new_size {
            let new_len = ArrayUtil::oversize(new_size, CHAR_BYTES);
            let mut new_buffer = vec![0u16; new_len];
            new_buffer[..self.term_buffer.len()].copy_from_slice(&self.term_buffer);
            self.term_buffer = new_buffer;
        }
        &mut self.term_buffer
    }

    /// `Objects.checkFromIndexSize(0, length, termBuffer.length)`
    /// (`CharTermAttributeImpl.java:77-81`): the JDK's
    /// `IndexOutOfBoundsException`, with Java's `int` length.
    fn set_length(&mut self, length: usize) {
        if length > self.term_buffer.len() {
            throw_index_out_of_bounds(&format!(
                "Range [0, 0 + {}) out of bounds for length {}",
                length as i32,
                self.term_buffer.len() as i32
            ));
        }
        self.term_length = length;
    }

    fn set_empty(&mut self) {
        self.term_length = 0;
    }

    fn length(&self) -> usize {
        self.term_length
    }

    /// `Objects.checkIndex(index, termLength)` (`CharTermAttributeImpl.java:104-107`):
    /// an index past the term panics with the JDK's `IndexOutOfBoundsException`
    /// message.
    fn char_at(&self, index: usize) -> u16 {
        if index >= self.term_length {
            throw_index_out_of_bounds(&format!(
                "Index {} out of bounds for length {}",
                index as i32, self.term_length as i32
            ));
        }
        self.term_buffer[index]
    }

    /// `Objects.checkFromToIndex(start, end, termLength)`
    /// (`CharTermAttributeImpl.java:110-113`): a range outside the term panics
    /// with the JDK's `IndexOutOfBoundsException` message.
    fn sub_sequence(&self, start: usize, end: usize) -> String {
        if !(start <= end && end <= self.term_length) {
            throw_index_out_of_bounds(&format!(
                "Range [{}, {}) out of bounds for length {}",
                start as i32, end as i32, self.term_length as i32
            ));
        }
        String::from_utf16_lossy(&self.term_buffer[start..end])
    }

    /// `append(String)` (`CharTermAttributeImpl.java:166-173`):
    /// `s.getChars(0, len, resizeBuffer(termLength + len), termLength)`.
    fn append_string(&mut self, s: Option<&str>) {
        let Some(s) = s else {
            // needed for Appendable compliance
            self.append_null();
            return;
        };
        let start_len = self.term_length;
        // PERF: an ASCII string is one unit per byte, written by a
        // length-known copy.
        if s.is_ascii() {
            let len = s.len();
            let buf = self.resize_buffer(start_len + len);
            for (dst, &b) in buf[start_len..start_len + len].iter_mut().zip(s.as_bytes()) {
                *dst = b as u16;
            }
            self.term_length += len;
            return;
        }
        let len = s.encode_utf16().count();
        {
            let buf = self.resize_buffer(start_len + len);
            for (dst, unit) in buf[start_len..start_len + len]
                .iter_mut()
                .zip(s.encode_utf16())
            {
                *dst = unit;
            }
        }
        self.term_length += len;
    }

    fn append_string_range(&mut self, s: Option<&str>, start: usize, end: usize) {
        // needed for Appendable compliance
        let s = s.unwrap_or("null");
        let unit_count = s.encode_utf16().count();
        if !(start <= end && end <= unit_count) {
            throw_index_out_of_bounds(&format!(
                "Range [{}, {}) out of bounds for length {}",
                start as i32, end as i32, unit_count as i32
            ));
        }
        let len = end - start;
        if len == 0 {
            return;
        }
        let start_len = self.term_length;
        {
            let buf = self.resize_buffer(start_len + len);
            for (dst, unit) in buf[start_len..start_len + len]
                .iter_mut()
                .zip(s.encode_utf16().skip(start))
            {
                *dst = unit;
            }
        }
        self.term_length += len;
    }

    fn append_char(&mut self, c: u16) {
        let start_len = self.term_length;
        {
            let buf = self.resize_buffer(start_len + 1);
            buf[start_len] = c;
        }
        self.term_length += 1;
    }

    fn append_char_term_attribute(&mut self, term_att: Option<&dyn CharTermAttribute>) {
        let Some(term_att) = term_att else {
            // needed for Appendable compliance
            self.append_null();
            return;
        };
        let len = term_att.length();
        let start_len = self.term_length;
        {
            let buf = self.resize_buffer(start_len + len);
            let src = term_att.buffer();
            buf[start_len..start_len + len].copy_from_slice(&src[..len]);
        }
        self.term_length += len;
    }

    fn term_string(&self) -> String {
        self.term()
    }
}

impl TermToBytesRefAttribute for CharTermAttributeImpl {
    /// Equivalent to `CharTermAttributeImpl.getBytesRef()`
    /// (`CharTermAttributeImpl.java:92-95`): `builder.copyChars(termBuffer, 0,
    /// termLength); return builder.get();`, on the attribute's one builder, so
    /// its buffer only grows when a term needs more room. The `BytesRef` a
    /// Rust caller receives is an owned copy of what Java's points to.
    fn get_bytes_ref(&self) -> BytesRef {
        let mut builder = self.builder.lock().unwrap_or_else(PoisonError::into_inner);
        builder.copy_chars_utf16(&self.term_buffer, 0, self.term_length);
        builder.get()
    }

    /// The UTF-8 encoding of the term, the bytes `get_bytes_ref` answers,
    /// written straight into `bytes`, whose buffer only grows when a term
    /// needs more room.
    ///
    /// The builder is not refilled: nothing reads it but `get_bytes_ref`,
    /// which refills it first, so the encoding is done once, into the
    /// caller's buffer, as Java's `getBytesRef()` does it once, into the
    /// builder whose bytes the caller then reads.
    fn copy_bytes_ref_to(&self, bytes: &mut BytesRef) {
        // PERF: one UTF-8 encoding, with no lock and no second copy.
        let text = &self.term_buffer[..self.term_length];
        let out = &mut bytes.bytes;
        out.clear();
        if text.iter().all(|&unit| unit < 0x80) {
            out.extend(text.iter().map(|&unit| unit as u8));
        } else {
            // `UnicodeUtil.UTF16toUTF8` into `maxUTF8Length` bytes, as
            // `BytesRefBuilder.copyChars` sizes it; a lone surrogate becomes
            // U+FFFD, as in Java.
            out.resize(UnicodeUtil::max_utf8_length(text.len()), 0);
            let written = UnicodeUtil::utf16_to_utf8(text, 0, text.len(), out);
            out.truncate(written);
        }
        bytes.offset = 0;
        bytes.length = out.len();
    }
}

impl Clone for CharTermAttributeImpl {
    fn clone(&self) -> Self {
        let mut clone = Self::new();
        clone.copy_buffer(&self.term_buffer, 0, self.term_length);
        // `t.builder.copyBytes(builder.get())` (`CharTermAttributeImpl.java:
        // 225-226`): the builder's current bytes, not a re-encoding of the term.
        let builder = self.builder.lock().unwrap_or_else(PoisonError::into_inner);
        let bytes = builder.get_ref();
        let mut copy = BytesRefBuilder::new();
        copy.copy_bytes(&bytes.bytes, bytes.offset, bytes.length);
        clone.builder = Mutex::new(copy);
        clone
    }
}

impl PartialEq for CharTermAttributeImpl {
    fn eq(&self, other: &Self) -> bool {
        if self.term_length != other.term_length {
            return false;
        }
        self.term_buffer[..self.term_length] == other.term_buffer[..other.term_length]
    }
}

impl Eq for CharTermAttributeImpl {}

impl Hash for CharTermAttributeImpl {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Feeds Java's `CharTermAttributeImpl.hashCode()` to the hasher, by
        // delegating to the `AttributeImpl::hash_code` that ports it. This
        // used to fold the buffer forwards as `31 * h + c`, which is not what
        // Java computes: `ArrayUtil.hashCode` walks the buffer *backwards*, so
        // the two disagreed on every term of two characters or more.
        state.write_i32(AttributeImpl::hash_code(self));
    }
}

impl Debug for CharTermAttributeImpl {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("CharTermAttributeImpl")
            .field("term", &self.term())
            .field("term_length", &self.term_length)
            .finish()
    }
}

impl Write for CharTermAttributeImpl {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.append_string(Some(s));
        Ok(())
    }

    fn write_char(&mut self, c: char) -> fmt::Result {
        let mut units = [0u16; 2];
        for &unit in c.encode_utf16(&mut units).iter() {
            self.append_char(unit);
        }
        Ok(())
    }
}

impl AttributeImpl for CharTermAttributeImpl {
    fn as_char_term_attribute(&self) -> Option<&dyn CharTermAttribute> {
        Some(self)
    }

    fn as_char_term_attribute_mut(&mut self) -> Option<&mut dyn CharTermAttribute> {
        Some(self)
    }

    fn as_term_to_bytes_ref_attribute(&self) -> Option<&dyn TermToBytesRefAttribute> {
        Some(self)
    }

    fn as_term_to_bytes_ref_attribute_mut(&mut self) -> Option<&mut dyn TermToBytesRefAttribute> {
        Some(self)
    }

    fn clear(&mut self) {
        self.term_length = 0;
    }

    /// Equivalent to `CharTermAttributeImpl.copyTo(AttributeImpl)`
    /// (`CharTermAttributeImpl.java:263-266`), which copies the term buffer
    /// only: the target's builder is scratch space that `get_bytes_ref`
    /// refills before every read.
    ///
    /// # Panics
    ///
    /// With Java's `ClassCastException` when `target` is not a
    /// [`CharTermAttribute`].
    fn copy_to(&self, target: &mut dyn AttributeImpl) {
        // PERF: no UTF-8 re-encoding and no builder allocation per copy
        // (`ShingleFilter` copies every input token at least twice).
        cast_target::<dyn CharTermAttribute>(
            target,
            "org.apache.lucene.analysis.tokenattributes.CharTermAttribute",
        )
        .copy_buffer(&self.term_buffer, 0, self.term_length);
    }

    fn reflect_with(&self, reflector: &mut dyn AttributeReflector) {
        reflector.reflect(
            TypeId::of::<dyn CharTermAttribute>(),
            "org.apache.lucene.analysis.tokenattributes.CharTermAttribute",
            "term",
            &self.term(),
        );
        reflector.reflect(
            TypeId::of::<dyn TermToBytesRefAttribute>(),
            "org.apache.lucene.analysis.tokenattributes.TermToBytesRefAttribute",
            "bytes",
            &self.get_bytes_ref(),
        );
    }

    fn clone_box(&self) -> Box<dyn AttributeImpl> {
        Box::new(self.clone())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn attribute_interfaces(&self) -> &'static [TypeId] {
        static_type_ids![
            CharTermAttributeImpl,
            dyn CharTermAttribute,
            dyn TermToBytesRefAttribute
        ]
    }

    /// Reports whether `other` holds the same term text.
    ///
    /// The term buffers are compared only up to `term_length`, so the unused
    /// tail of an oversized buffer never takes part.
    ///
    /// Divergence: Java's `other instanceof CharTermAttributeImpl` also accepts
    /// a `PackedTokenAttributeImpl`, which extends it
    /// (`PackedTokenAttributeImpl.java` line 35). Rust has no implementation
    /// inheritance, so the subclass is matched explicitly to keep the same
    /// answer.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.CharTermAttributeImpl#equals`.
    fn equals(&self, other: &dyn AttributeImpl) -> bool {
        if same_instance(self, other) {
            return true;
        }
        if let Some(o) = other.as_any().downcast_ref::<CharTermAttributeImpl>() {
            return self == o;
        }
        if let Some(o) = other.as_any().downcast_ref::<PackedTokenAttributeImpl>() {
            return *self == o.term;
        }
        false
    }

    /// Returns the hash of the term text.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.CharTermAttributeImpl#hashCode`.
    fn hash_code(&self) -> i32 {
        let mut code = self.term_length as i32;
        code = code.wrapping_mul(31).wrapping_add(ArrayUtil::hash_code(
            &self.term_buffer,
            0,
            self.term_length,
        ));
        code
    }
}

// -----------------------------------------------------------------------------
// OffsetAttribute
// -----------------------------------------------------------------------------

/// Port of `org.apache.lucene.analysis.tokenattributes.OffsetAttribute`.
///
/// The start and end character offset of a token.
pub trait OffsetAttribute: Attribute {
    /// Returns the token's starting offset.
    fn start_offset(&self) -> i32;

    /// Sets the starting and ending offsets.
    ///
    /// # Panics
    ///
    /// Panics if `start_offset` is negative or `end_offset` is less than
    /// `start_offset`.
    fn set_offset(&mut self, start_offset: i32, end_offset: i32);

    /// Returns the token's ending offset.
    fn end_offset(&self) -> i32;
}

/// Port of `org.apache.lucene.analysis.tokenattributes.OffsetAttributeImpl`.
///
/// Default implementation of [`OffsetAttribute`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct OffsetAttributeImpl {
    start_offset: i32,
    end_offset: i32,
}

impl OffsetAttributeImpl {
    /// Creates an attribute with both offsets set to zero.
    pub fn new() -> Self {
        Self::default()
    }
}

impl Attribute for OffsetAttributeImpl {}

impl OffsetAttribute for OffsetAttributeImpl {
    fn start_offset(&self) -> i32 {
        self.start_offset
    }

    fn set_offset(&mut self, start_offset: i32, end_offset: i32) {
        // `throw new IllegalArgumentException(...)` (`OffsetAttributeImpl.java:44-51`,
        // `PackedTokenAttributeImpl.java:125-132`).
        if start_offset < 0 || end_offset < start_offset {
            crate::store::java_nio_file::throw_unchecked(
                "java.lang.IllegalArgumentException",
                Some(&format!(
                    "startOffset must be non-negative, and endOffset must be >= startOffset; got startOffset={start_offset},endOffset={end_offset}"
                )),
            );
        }
        self.start_offset = start_offset;
        self.end_offset = end_offset;
    }

    fn end_offset(&self) -> i32 {
        self.end_offset
    }
}

impl AttributeImpl for OffsetAttributeImpl {
    fn as_offset_attribute(&self) -> Option<&dyn OffsetAttribute> {
        Some(self)
    }

    fn as_offset_attribute_mut(&mut self) -> Option<&mut dyn OffsetAttribute> {
        Some(self)
    }

    fn clear(&mut self) {
        self.start_offset = 0;
        self.end_offset = 0;
    }

    /// Equivalent to `OffsetAttributeImpl.copyTo(AttributeImpl)`
    /// (`OffsetAttributeImpl.java:91-94`).
    ///
    /// # Panics
    ///
    /// With Java's `ClassCastException` when `target` is not a
    /// [`OffsetAttribute`].
    fn copy_to(&self, target: &mut dyn AttributeImpl) {
        cast_target::<dyn OffsetAttribute>(
            target,
            "org.apache.lucene.analysis.tokenattributes.OffsetAttribute",
        )
        .set_offset(self.start_offset, self.end_offset);
    }

    fn reflect_with(&self, reflector: &mut dyn AttributeReflector) {
        reflector.reflect(
            TypeId::of::<dyn OffsetAttribute>(),
            "org.apache.lucene.analysis.tokenattributes.OffsetAttribute",
            "startOffset",
            &self.start_offset,
        );
        reflector.reflect(
            TypeId::of::<dyn OffsetAttribute>(),
            "org.apache.lucene.analysis.tokenattributes.OffsetAttribute",
            "endOffset",
            &self.end_offset,
        );
    }

    fn clone_box(&self) -> Box<dyn AttributeImpl> {
        Box::new(self.clone())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn attribute_interfaces(&self) -> &'static [TypeId] {
        static_type_ids![OffsetAttributeImpl, dyn OffsetAttribute]
    }

    /// Reports whether `other` carries the same start and end offset.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.OffsetAttributeImpl#equals`.
    fn equals(&self, other: &dyn AttributeImpl) -> bool {
        if same_instance(self, other) {
            return true;
        }
        match other.as_any().downcast_ref::<OffsetAttributeImpl>() {
            Some(o) => o.start_offset == self.start_offset && o.end_offset == self.end_offset,
            None => false,
        }
    }

    /// Returns the hash of the two offsets.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.OffsetAttributeImpl#hashCode`.
    fn hash_code(&self) -> i32 {
        let mut code = self.start_offset;
        code = code.wrapping_mul(31).wrapping_add(self.end_offset);
        code
    }
}

// -----------------------------------------------------------------------------
// PositionIncrementAttribute
// -----------------------------------------------------------------------------

/// Port of `org.apache.lucene.analysis.tokenattributes.PositionIncrementAttribute`.
///
/// Determines the position of this token relative to the previous token.
pub trait PositionIncrementAttribute: Attribute {
    /// Sets the position increment.
    ///
    /// # Panics
    ///
    /// Panics if `position_increment` is negative.
    fn set_position_increment(&mut self, position_increment: i32);

    /// Returns the position increment.
    fn get_position_increment(&self) -> i32;
}

/// Port of `org.apache.lucene.analysis.tokenattributes.PositionIncrementAttributeImpl`.
///
/// Default implementation of [`PositionIncrementAttribute`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PositionIncrementAttributeImpl {
    position_increment: i32,
}

impl Default for PositionIncrementAttributeImpl {
    fn default() -> Self {
        Self::new()
    }
}

impl PositionIncrementAttributeImpl {
    /// Creates an attribute with position increment of 1.
    pub fn new() -> Self {
        Self {
            position_increment: 1,
        }
    }
}

impl Attribute for PositionIncrementAttributeImpl {}

impl PositionIncrementAttribute for PositionIncrementAttributeImpl {
    fn set_position_increment(&mut self, position_increment: i32) {
        assert!(
            position_increment >= 0,
            "Position increment must be zero or greater; got {position_increment}"
        );
        self.position_increment = position_increment;
    }

    fn get_position_increment(&self) -> i32 {
        self.position_increment
    }
}

impl AttributeImpl for PositionIncrementAttributeImpl {
    fn as_position_increment_attribute(&self) -> Option<&dyn PositionIncrementAttribute> {
        Some(self)
    }

    fn as_position_increment_attribute_mut(
        &mut self,
    ) -> Option<&mut dyn PositionIncrementAttribute> {
        Some(self)
    }

    fn clear(&mut self) {
        self.position_increment = 1;
    }

    fn end(&mut self) {
        self.position_increment = 0;
    }

    /// Equivalent to `PositionIncrementAttributeImpl.copyTo(AttributeImpl)`
    /// (`PositionIncrementAttributeImpl.java:73-76`).
    ///
    /// # Panics
    ///
    /// With Java's `ClassCastException` when `target` is not a
    /// [`PositionIncrementAttribute`].
    fn copy_to(&self, target: &mut dyn AttributeImpl) {
        cast_target::<dyn PositionIncrementAttribute>(
            target,
            "org.apache.lucene.analysis.tokenattributes.PositionIncrementAttribute",
        )
        .set_position_increment(self.position_increment);
    }

    fn reflect_with(&self, reflector: &mut dyn AttributeReflector) {
        reflector.reflect(
            TypeId::of::<dyn PositionIncrementAttribute>(),
            "org.apache.lucene.analysis.tokenattributes.PositionIncrementAttribute",
            "positionIncrement",
            &self.position_increment,
        );
    }

    fn clone_box(&self) -> Box<dyn AttributeImpl> {
        Box::new(self.clone())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn attribute_interfaces(&self) -> &'static [TypeId] {
        static_type_ids![
            PositionIncrementAttributeImpl,
            dyn PositionIncrementAttribute
        ]
    }

    /// Reports whether `other` carries the same position increment.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.PositionIncrementAttributeImpl#equals`.
    fn equals(&self, other: &dyn AttributeImpl) -> bool {
        if same_instance(self, other) {
            return true;
        }
        match other
            .as_any()
            .downcast_ref::<PositionIncrementAttributeImpl>()
        {
            Some(o) => o.position_increment == self.position_increment,
            None => false,
        }
    }

    /// Returns the position increment, which is its own hash.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.PositionIncrementAttributeImpl#hashCode`.
    fn hash_code(&self) -> i32 {
        self.position_increment
    }
}

// -----------------------------------------------------------------------------
// PositionLengthAttribute
// -----------------------------------------------------------------------------

/// Port of `org.apache.lucene.analysis.tokenattributes.PositionLengthAttribute`.
///
/// Determines how many positions this token spans.
pub trait PositionLengthAttribute: Attribute {
    /// Sets the position length.
    ///
    /// # Panics
    ///
    /// Panics if `position_length` is less than 1.
    fn set_position_length(&mut self, position_length: i32);

    /// Returns the position length.
    fn get_position_length(&self) -> i32;
}

/// Port of `org.apache.lucene.analysis.tokenattributes.PositionLengthAttributeImpl`.
///
/// Default implementation of [`PositionLengthAttribute`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PositionLengthAttributeImpl {
    position_length: i32,
}

impl Default for PositionLengthAttributeImpl {
    fn default() -> Self {
        Self::new()
    }
}

impl PositionLengthAttributeImpl {
    /// Creates an attribute with position length of 1.
    pub fn new() -> Self {
        Self { position_length: 1 }
    }
}

impl Attribute for PositionLengthAttributeImpl {}

impl PositionLengthAttribute for PositionLengthAttributeImpl {
    fn set_position_length(&mut self, position_length: i32) {
        assert!(
            position_length >= 1,
            "Position length must be 1 or greater; got {position_length}"
        );
        self.position_length = position_length;
    }

    fn get_position_length(&self) -> i32 {
        self.position_length
    }
}

impl AttributeImpl for PositionLengthAttributeImpl {
    fn as_position_length_attribute(&self) -> Option<&dyn PositionLengthAttribute> {
        Some(self)
    }

    fn as_position_length_attribute_mut(&mut self) -> Option<&mut dyn PositionLengthAttribute> {
        Some(self)
    }

    fn clear(&mut self) {
        self.position_length = 1;
    }

    /// Equivalent to `PositionLengthAttributeImpl.copyTo(AttributeImpl)`
    /// (`PositionLengthAttributeImpl.java:67-70`).
    ///
    /// # Panics
    ///
    /// With Java's `ClassCastException` when `target` is not a
    /// [`PositionLengthAttribute`].
    fn copy_to(&self, target: &mut dyn AttributeImpl) {
        cast_target::<dyn PositionLengthAttribute>(
            target,
            "org.apache.lucene.analysis.tokenattributes.PositionLengthAttribute",
        )
        .set_position_length(self.position_length);
    }

    fn reflect_with(&self, reflector: &mut dyn AttributeReflector) {
        reflector.reflect(
            TypeId::of::<dyn PositionLengthAttribute>(),
            "org.apache.lucene.analysis.tokenattributes.PositionLengthAttribute",
            "positionLength",
            &self.position_length,
        );
    }

    fn clone_box(&self) -> Box<dyn AttributeImpl> {
        Box::new(self.clone())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn attribute_interfaces(&self) -> &'static [TypeId] {
        static_type_ids![PositionLengthAttributeImpl, dyn PositionLengthAttribute]
    }

    /// Reports whether `other` carries the same position length.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.PositionLengthAttributeImpl#equals`.
    fn equals(&self, other: &dyn AttributeImpl) -> bool {
        if same_instance(self, other) {
            return true;
        }
        match other.as_any().downcast_ref::<PositionLengthAttributeImpl>() {
            Some(o) => o.position_length == self.position_length,
            None => false,
        }
    }

    /// Returns the position length, which is its own hash.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.PositionLengthAttributeImpl#hashCode`.
    fn hash_code(&self) -> i32 {
        self.position_length
    }
}

// -----------------------------------------------------------------------------
// TypeAttribute
// -----------------------------------------------------------------------------

/// The default lexical type value, matching Lucene's `"word"`.
pub const DEFAULT_TYPE: &str = "word";

/// Port of `org.apache.lucene.analysis.tokenattributes.TypeAttribute`.
///
/// A token's lexical type.
pub trait TypeAttribute: Attribute {
    /// Returns the lexical type.
    fn type_value(&self) -> &str;

    /// Sets the lexical type.
    fn set_type(&mut self, type_value: String);

    /// Sets the lexical type to a constant.
    ///
    /// **This has no counterpart in Lucene 10.6.1**, where `setType(String)`
    /// stores the reference it is given, so a tokenizer setting one of its
    /// constant type names (`StandardTokenizer.java:168`) copies nothing. The
    /// implementations of this crate keep such a constant without copying it;
    /// the default is [`set_type`](Self::set_type) with a copy.
    fn set_type_static(&mut self, type_value: &'static str) {
        self.set_type(type_value.to_string());
    }
}

/// Java's `target.setType(type)`: the reference is copied, so a constant type
/// name stays one.
fn copy_type(type_value: Cow<'static, str>, target: &mut dyn TypeAttribute) {
    match type_value {
        Cow::Borrowed(type_value) => target.set_type_static(type_value),
        Cow::Owned(type_value) => target.set_type(type_value),
    }
}

/// Port of `org.apache.lucene.analysis.tokenattributes.TypeAttributeImpl`.
///
/// Default implementation of [`TypeAttribute`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TypeAttributeImpl {
    /// Java's `String type`: a reference, so the default type and the
    /// constant names a tokenizer sets are borrowed, not copied.
    type_value: Cow<'static, str>,
}

impl Default for TypeAttributeImpl {
    fn default() -> Self {
        Self::new()
    }
}

impl TypeAttributeImpl {
    /// Creates an attribute with the default type.
    pub fn new() -> Self {
        Self {
            type_value: Cow::Borrowed(DEFAULT_TYPE),
        }
    }

    /// Creates an attribute with the given type.
    ///
    /// Equivalent to the constructor `TypeAttributeImpl(String)`.
    pub fn with_type(type_value: String) -> Self {
        Self {
            type_value: Cow::Owned(type_value),
        }
    }
}

impl Attribute for TypeAttributeImpl {}

impl TypeAttribute for TypeAttributeImpl {
    fn type_value(&self) -> &str {
        &self.type_value
    }

    fn set_type(&mut self, type_value: String) {
        self.type_value = Cow::Owned(type_value);
    }

    fn set_type_static(&mut self, type_value: &'static str) {
        self.type_value = Cow::Borrowed(type_value);
    }
}

impl AttributeImpl for TypeAttributeImpl {
    fn as_type_attribute(&self) -> Option<&dyn TypeAttribute> {
        Some(self)
    }

    fn as_type_attribute_mut(&mut self) -> Option<&mut dyn TypeAttribute> {
        Some(self)
    }

    fn clear(&mut self) {
        // `type = DEFAULT_TYPE`: the constant, not a copy of it.
        self.type_value = Cow::Borrowed(DEFAULT_TYPE);
    }

    /// Equivalent to `TypeAttributeImpl.copyTo(AttributeImpl)`
    /// (`TypeAttributeImpl.java:71-74`).
    ///
    /// # Panics
    ///
    /// With Java's `ClassCastException` when `target` is not a
    /// [`TypeAttribute`].
    fn copy_to(&self, target: &mut dyn AttributeImpl) {
        copy_type(
            self.type_value.clone(),
            cast_target::<dyn TypeAttribute>(
                target,
                "org.apache.lucene.analysis.tokenattributes.TypeAttribute",
            ),
        );
    }

    fn reflect_with(&self, reflector: &mut dyn AttributeReflector) {
        reflector.reflect(
            TypeId::of::<dyn TypeAttribute>(),
            "org.apache.lucene.analysis.tokenattributes.TypeAttribute",
            "type",
            &self.type_value,
        );
    }

    fn clone_box(&self) -> Box<dyn AttributeImpl> {
        Box::new(self.clone())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn attribute_interfaces(&self) -> &'static [TypeId] {
        static_type_ids![TypeAttributeImpl, dyn TypeAttribute]
    }

    /// Reports whether `other` carries the same lexical type.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.TypeAttributeImpl#equals`.
    fn equals(&self, other: &dyn AttributeImpl) -> bool {
        if same_instance(self, other) {
            return true;
        }
        match other.as_any().downcast_ref::<TypeAttributeImpl>() {
            Some(o) => o.type_value == self.type_value,
            None => false,
        }
    }

    /// Returns the hash of the lexical type.
    ///
    /// Divergence: Java answers `0` for a null `type`
    /// (`TypeAttributeImpl.java` line 67). The port's `type_value` is a
    /// `String`, which is never null, so that branch has no counterpart.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.TypeAttributeImpl#hashCode`.
    fn hash_code(&self) -> i32 {
        java_string_hash_code(&self.type_value)
    }
}

// -----------------------------------------------------------------------------
// PackedTokenAttributeImpl
// -----------------------------------------------------------------------------

/// A single reusable attribute implementation that combines
/// [`CharTermAttribute`], [`OffsetAttribute`],
/// [`PositionIncrementAttribute`], [`PositionLengthAttribute`],
/// [`TypeAttribute`] and [`TermFrequencyAttribute`].
///
/// Equivalent to `org.apache.lucene.analysis.tokenattributes.PackedTokenAttributeImpl`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackedTokenAttributeImpl {
    term: CharTermAttributeImpl,
    start_offset: i32,
    end_offset: i32,
    position_increment: i32,
    position_length: i32,
    /// Java's `String type`; see [`TypeAttributeImpl`].
    type_value: Cow<'static, str>,
    term_frequency: i32,
}

impl Default for PackedTokenAttributeImpl {
    fn default() -> Self {
        Self::new()
    }
}

impl PackedTokenAttributeImpl {
    /// Creates a packed token attribute with all default values.
    pub fn new() -> Self {
        Self {
            term: CharTermAttributeImpl::new(),
            start_offset: 0,
            end_offset: 0,
            position_increment: 1,
            position_length: 1,
            type_value: Cow::Borrowed(DEFAULT_TYPE),
            term_frequency: 1,
        }
    }

    /// Returns the current term text as a `String`.
    ///
    /// Equivalent to `toString()`, which `PackedTokenAttributeImpl` inherits
    /// from `CharTermAttributeImpl` (`CharTermAttributeImpl.java:252-254`):
    /// the first `length()` characters of the term buffer.
    pub fn term(&self) -> String {
        self.term.term_string()
    }
}

impl Attribute for PackedTokenAttributeImpl {}

impl CharTermAttribute for PackedTokenAttributeImpl {
    // PERF (rmp #691, F22-5-1): see `CharTermAttributeImpl::copy_buffer`.
    #[inline(always)]
    fn copy_buffer(&mut self, buffer: &[u16], offset: usize, length: usize) {
        self.term.copy_buffer(buffer, offset, length);
    }

    fn buffer(&self) -> &[u16] {
        self.term.buffer()
    }

    fn buffer_mut(&mut self) -> &mut [u16] {
        self.term.buffer_mut()
    }

    fn resize_buffer(&mut self, new_size: usize) -> &mut [u16] {
        self.term.resize_buffer(new_size)
    }

    fn set_length(&mut self, length: usize) {
        self.term.set_length(length);
    }

    fn set_empty(&mut self) {
        self.term.set_empty();
    }

    fn length(&self) -> usize {
        self.term.length()
    }

    fn char_at(&self, index: usize) -> u16 {
        self.term.char_at(index)
    }

    fn sub_sequence(&self, start: usize, end: usize) -> String {
        self.term.sub_sequence(start, end)
    }

    fn append_string(&mut self, s: Option<&str>) {
        self.term.append_string(s);
    }

    fn append_string_range(&mut self, s: Option<&str>, start: usize, end: usize) {
        self.term.append_string_range(s, start, end);
    }

    fn append_char(&mut self, c: u16) {
        self.term.append_char(c);
    }

    fn append_char_term_attribute(&mut self, term_att: Option<&dyn CharTermAttribute>) {
        self.term.append_char_term_attribute(term_att);
    }
}

impl TermToBytesRefAttribute for PackedTokenAttributeImpl {
    fn get_bytes_ref(&self) -> BytesRef {
        self.term.get_bytes_ref()
    }

    /// Delegates to the term, as `get_bytes_ref` does, so the term's own
    /// buffer-reusing copy applies (`PackedTokenAttributeImpl` extends
    /// `CharTermAttributeImpl` in Java and inherits its `getBytesRef()`).
    fn copy_bytes_ref_to(&self, bytes: &mut BytesRef) {
        self.term.copy_bytes_ref_to(bytes);
    }
}

impl OffsetAttribute for PackedTokenAttributeImpl {
    fn start_offset(&self) -> i32 {
        self.start_offset
    }

    fn set_offset(&mut self, start_offset: i32, end_offset: i32) {
        // `throw new IllegalArgumentException(...)` (`OffsetAttributeImpl.java:44-51`,
        // `PackedTokenAttributeImpl.java:125-132`).
        if start_offset < 0 || end_offset < start_offset {
            crate::store::java_nio_file::throw_unchecked(
                "java.lang.IllegalArgumentException",
                Some(&format!(
                    "startOffset must be non-negative, and endOffset must be >= startOffset; got startOffset={start_offset},endOffset={end_offset}"
                )),
            );
        }
        self.start_offset = start_offset;
        self.end_offset = end_offset;
    }

    fn end_offset(&self) -> i32 {
        self.end_offset
    }
}

impl PositionIncrementAttribute for PackedTokenAttributeImpl {
    fn set_position_increment(&mut self, position_increment: i32) {
        assert!(
            position_increment >= 0,
            "Increment must be zero or greater: {position_increment}"
        );
        self.position_increment = position_increment;
    }

    fn get_position_increment(&self) -> i32 {
        self.position_increment
    }
}

impl PositionLengthAttribute for PackedTokenAttributeImpl {
    fn set_position_length(&mut self, position_length: i32) {
        assert!(
            position_length >= 1,
            "Position length must be 1 or greater; got {position_length}"
        );
        self.position_length = position_length;
    }

    fn get_position_length(&self) -> i32 {
        self.position_length
    }
}

impl TypeAttribute for PackedTokenAttributeImpl {
    fn type_value(&self) -> &str {
        &self.type_value
    }

    fn set_type(&mut self, type_value: String) {
        self.type_value = Cow::Owned(type_value);
    }

    fn set_type_static(&mut self, type_value: &'static str) {
        self.type_value = Cow::Borrowed(type_value);
    }
}

/// `if (termFrequency < 1) throw new IllegalArgumentException("Term
/// frequency must be 1 or greater; got " + termFrequency)`, the check
/// `PackedTokenAttributeImpl.setTermFrequency` and
/// `TermFrequencyAttributeImpl.setTermFrequency` make: the setter returns
/// nothing, so the unchecked exception is thrown as a panic the test
/// framework and the analysis consumers read back as that class.
fn check_term_frequency(term_frequency: i32) {
    if term_frequency < 1 {
        crate::store::java_nio_file::throw_unchecked(
            "java.lang.IllegalArgumentException",
            Some(&format!(
                "Term frequency must be 1 or greater; got {term_frequency}"
            )),
        );
    }
}

impl TermFrequencyAttribute for PackedTokenAttributeImpl {
    /// Throws (panics with) Java's `IllegalArgumentException` for a
    /// frequency below 1.
    fn set_term_frequency(&mut self, term_frequency: i32) {
        check_term_frequency(term_frequency);
        self.term_frequency = term_frequency;
    }

    fn get_term_frequency(&self) -> i32 {
        self.term_frequency
    }
}

impl Hash for PackedTokenAttributeImpl {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.term.hash(state);
        self.start_offset.hash(state);
        self.end_offset.hash(state);
        self.position_increment.hash(state);
        self.position_length.hash(state);
        self.type_value.hash(state);
        self.term_frequency.hash(state);
    }
}

impl AttributeImpl for PackedTokenAttributeImpl {
    fn as_char_term_attribute(&self) -> Option<&dyn CharTermAttribute> {
        Some(self)
    }

    fn as_char_term_attribute_mut(&mut self) -> Option<&mut dyn CharTermAttribute> {
        Some(self)
    }

    fn as_term_to_bytes_ref_attribute(&self) -> Option<&dyn TermToBytesRefAttribute> {
        Some(self)
    }

    fn as_term_to_bytes_ref_attribute_mut(&mut self) -> Option<&mut dyn TermToBytesRefAttribute> {
        Some(self)
    }

    fn as_offset_attribute(&self) -> Option<&dyn OffsetAttribute> {
        Some(self)
    }

    fn as_offset_attribute_mut(&mut self) -> Option<&mut dyn OffsetAttribute> {
        Some(self)
    }

    fn as_position_increment_attribute(&self) -> Option<&dyn PositionIncrementAttribute> {
        Some(self)
    }

    fn as_position_increment_attribute_mut(
        &mut self,
    ) -> Option<&mut dyn PositionIncrementAttribute> {
        Some(self)
    }

    fn as_position_length_attribute(&self) -> Option<&dyn PositionLengthAttribute> {
        Some(self)
    }

    fn as_position_length_attribute_mut(&mut self) -> Option<&mut dyn PositionLengthAttribute> {
        Some(self)
    }

    fn as_type_attribute(&self) -> Option<&dyn TypeAttribute> {
        Some(self)
    }

    fn as_type_attribute_mut(&mut self) -> Option<&mut dyn TypeAttribute> {
        Some(self)
    }

    fn as_term_frequency_attribute(&self) -> Option<&dyn TermFrequencyAttribute> {
        Some(self)
    }

    fn as_term_frequency_attribute_mut(&mut self) -> Option<&mut dyn TermFrequencyAttribute> {
        Some(self)
    }

    fn clear(&mut self) {
        self.term.clear();
        self.start_offset = 0;
        self.end_offset = 0;
        self.position_increment = 1;
        self.position_length = 1;
        self.term_frequency = 1;
        // `type = DEFAULT_TYPE`: the constant, not a copy of it.
        self.type_value = Cow::Borrowed(DEFAULT_TYPE);
    }

    /// Resets every field, then sets the position increment to `0`.
    ///
    /// Equivalent to `PackedTokenAttributeImpl.end()`
    /// (`PackedTokenAttributeImpl.java:182-187`): `super.end()` is
    /// `AttributeImpl.end()`, which calls the overridden `clear()`, and only
    /// the value that differs from `clear()` is set afterwards.
    fn end(&mut self) {
        AttributeImpl::clear(self);
        self.position_increment = 0;
    }

    /// Equivalent to `PackedTokenAttributeImpl.copyTo(AttributeImpl)`
    /// (`PackedTokenAttributeImpl.java:224-241`): the fields of another
    /// packed attribute, or, for any other class, `super.copyTo(target)` and
    /// then each interface in turn. The interfaces before the first one
    /// `target` lacks are written.
    ///
    /// # Panics
    ///
    /// With Java's `ClassCastException` when `target` lacks one of the
    /// interfaces this attribute implements.
    fn copy_to(&self, target: &mut dyn AttributeImpl) {
        if let Some(t) = target
            .as_any_mut()
            .downcast_mut::<PackedTokenAttributeImpl>()
        {
            self.term.copy_to(&mut t.term);
            t.set_offset(self.start_offset, self.end_offset);
            t.set_position_increment(self.position_increment);
            t.set_position_length(self.position_length);
            t.type_value = self.type_value.clone();
            t.term_frequency = self.term_frequency;
        } else {
            self.term.copy_to(target);
            cast_target::<dyn OffsetAttribute>(
                target,
                "org.apache.lucene.analysis.tokenattributes.OffsetAttribute",
            )
            .set_offset(self.start_offset, self.end_offset);
            cast_target::<dyn PositionIncrementAttribute>(
                target,
                "org.apache.lucene.analysis.tokenattributes.PositionIncrementAttribute",
            )
            .set_position_increment(self.position_increment);
            cast_target::<dyn PositionLengthAttribute>(
                target,
                "org.apache.lucene.analysis.tokenattributes.PositionLengthAttribute",
            )
            .set_position_length(self.position_length);
            copy_type(
                self.type_value.clone(),
                cast_target::<dyn TypeAttribute>(
                    target,
                    "org.apache.lucene.analysis.tokenattributes.TypeAttribute",
                ),
            );
            cast_target::<dyn TermFrequencyAttribute>(
                target,
                "org.apache.lucene.analysis.tokenattributes.TermFrequencyAttribute",
            )
            .set_term_frequency(self.term_frequency);
        }
    }

    fn reflect_with(&self, reflector: &mut dyn AttributeReflector) {
        self.term.reflect_with(reflector);
        reflector.reflect(
            TypeId::of::<dyn OffsetAttribute>(),
            "org.apache.lucene.analysis.tokenattributes.OffsetAttribute",
            "startOffset",
            &self.start_offset,
        );
        reflector.reflect(
            TypeId::of::<dyn OffsetAttribute>(),
            "org.apache.lucene.analysis.tokenattributes.OffsetAttribute",
            "endOffset",
            &self.end_offset,
        );
        reflector.reflect(
            TypeId::of::<dyn PositionIncrementAttribute>(),
            "org.apache.lucene.analysis.tokenattributes.PositionIncrementAttribute",
            "positionIncrement",
            &self.position_increment,
        );
        reflector.reflect(
            TypeId::of::<dyn PositionLengthAttribute>(),
            "org.apache.lucene.analysis.tokenattributes.PositionLengthAttribute",
            "positionLength",
            &self.position_length,
        );
        reflector.reflect(
            TypeId::of::<dyn TypeAttribute>(),
            "org.apache.lucene.analysis.tokenattributes.TypeAttribute",
            "type",
            &self.type_value,
        );
        reflector.reflect(
            TypeId::of::<dyn TermFrequencyAttribute>(),
            "org.apache.lucene.analysis.tokenattributes.TermFrequencyAttribute",
            "termFrequency",
            &self.term_frequency,
        );
    }

    fn clone_box(&self) -> Box<dyn AttributeImpl> {
        Box::new(self.clone())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn attribute_interfaces(&self) -> &'static [TypeId] {
        static_type_ids![
            PackedTokenAttributeImpl,
            dyn CharTermAttribute,
            dyn TermToBytesRefAttribute,
            dyn OffsetAttribute,
            dyn PositionIncrementAttribute,
            dyn PositionLengthAttribute,
            dyn TypeAttribute,
            dyn TermFrequencyAttribute
        ]
    }

    /// Reports whether `other` carries the same term text, offsets, position
    /// data, lexical type and term frequency.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.PackedTokenAttributeImpl#equals`,
    /// whose last conjunct is `super.equals(obj)` — the term-buffer comparison
    /// `CharTermAttributeImpl` performs, which here is the `PartialEq` of the
    /// held [`CharTermAttributeImpl`].
    fn equals(&self, other: &dyn AttributeImpl) -> bool {
        if same_instance(self, other) {
            return true;
        }
        match other.as_any().downcast_ref::<PackedTokenAttributeImpl>() {
            Some(o) => {
                self.start_offset == o.start_offset
                    && self.end_offset == o.end_offset
                    && self.position_increment == o.position_increment
                    && self.position_length == o.position_length
                    && self.type_value == o.type_value
                    && self.term_frequency == o.term_frequency
                    && self.term == o.term
            }
            None => false,
        }
    }

    /// Returns the hash of every packed field, seeded with the term text's own
    /// hash.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.PackedTokenAttributeImpl#hashCode`,
    /// which starts from `super.hashCode()` — the term-text hash of
    /// `CharTermAttributeImpl`.
    fn hash_code(&self) -> i32 {
        let mut code = AttributeImpl::hash_code(&self.term);
        code = code.wrapping_mul(31).wrapping_add(self.start_offset);
        code = code.wrapping_mul(31).wrapping_add(self.end_offset);
        code = code.wrapping_mul(31).wrapping_add(self.position_increment);
        code = code.wrapping_mul(31).wrapping_add(self.position_length);
        code = code
            .wrapping_mul(31)
            .wrapping_add(java_string_hash_code(&self.type_value));
        code = code.wrapping_mul(31).wrapping_add(self.term_frequency);
        code
    }
}

// -----------------------------------------------------------------------------
// TermFrequencyAttribute
// -----------------------------------------------------------------------------

/// Port of `org.apache.lucene.analysis.tokenattributes.TermFrequencyAttribute`.
///
/// Custom term frequency within one document.
pub trait TermFrequencyAttribute: Attribute {
    /// Sets the custom term frequency.
    ///
    /// # Panics
    ///
    /// Panics if `term_frequency` is less than 1.
    fn set_term_frequency(&mut self, term_frequency: i32);

    /// Returns the custom term frequency.
    fn get_term_frequency(&self) -> i32;
}

/// Port of `org.apache.lucene.analysis.tokenattributes.TermFrequencyAttributeImpl`.
///
/// Default implementation of [`TermFrequencyAttribute`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TermFrequencyAttributeImpl {
    term_frequency: i32,
}

impl Default for TermFrequencyAttributeImpl {
    fn default() -> Self {
        Self::new()
    }
}

impl TermFrequencyAttributeImpl {
    /// Creates an attribute with term frequency of 1.
    pub fn new() -> Self {
        Self { term_frequency: 1 }
    }
}

impl Attribute for TermFrequencyAttributeImpl {}

impl TermFrequencyAttribute for TermFrequencyAttributeImpl {
    /// Throws (panics with) Java's `IllegalArgumentException` for a
    /// frequency below 1.
    fn set_term_frequency(&mut self, term_frequency: i32) {
        check_term_frequency(term_frequency);
        self.term_frequency = term_frequency;
    }

    fn get_term_frequency(&self) -> i32 {
        self.term_frequency
    }
}

impl AttributeImpl for TermFrequencyAttributeImpl {
    fn as_term_frequency_attribute(&self) -> Option<&dyn TermFrequencyAttribute> {
        Some(self)
    }

    fn as_term_frequency_attribute_mut(&mut self) -> Option<&mut dyn TermFrequencyAttribute> {
        Some(self)
    }

    fn clear(&mut self) {
        self.term_frequency = 1;
    }

    fn end(&mut self) {
        self.term_frequency = 1;
    }

    /// Equivalent to `TermFrequencyAttributeImpl.copyTo(AttributeImpl)`
    /// (`TermFrequencyAttributeImpl.java:72-75`).
    ///
    /// # Panics
    ///
    /// With Java's `ClassCastException` when `target` is not a
    /// [`TermFrequencyAttribute`].
    fn copy_to(&self, target: &mut dyn AttributeImpl) {
        cast_target::<dyn TermFrequencyAttribute>(
            target,
            "org.apache.lucene.analysis.tokenattributes.TermFrequencyAttribute",
        )
        .set_term_frequency(self.term_frequency);
    }

    fn reflect_with(&self, reflector: &mut dyn AttributeReflector) {
        reflector.reflect(
            TypeId::of::<dyn TermFrequencyAttribute>(),
            "org.apache.lucene.analysis.tokenattributes.TermFrequencyAttribute",
            "termFrequency",
            &self.term_frequency,
        );
    }

    fn clone_box(&self) -> Box<dyn AttributeImpl> {
        Box::new(self.clone())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn attribute_interfaces(&self) -> &'static [TypeId] {
        static_type_ids![TermFrequencyAttributeImpl, dyn TermFrequencyAttribute]
    }

    /// Reports whether `other` carries the same term frequency.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.TermFrequencyAttributeImpl#equals`.
    fn equals(&self, other: &dyn AttributeImpl) -> bool {
        if same_instance(self, other) {
            return true;
        }
        match other.as_any().downcast_ref::<TermFrequencyAttributeImpl>() {
            Some(o) => o.term_frequency == self.term_frequency,
            None => false,
        }
    }

    /// Returns the term frequency, which is its own hash.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.TermFrequencyAttributeImpl#hashCode`.
    fn hash_code(&self) -> i32 {
        self.term_frequency
    }
}

// -----------------------------------------------------------------------------
// KeywordAttribute
// -----------------------------------------------------------------------------

/// Port of `org.apache.lucene.analysis.tokenattributes.KeywordAttribute`.
///
/// Marks a token as a keyword.
pub trait KeywordAttribute: Attribute {
    /// Returns `true` if the current token is a keyword.
    fn is_keyword(&self) -> bool;

    /// Marks the current token as a keyword.
    fn set_keyword(&mut self, is_keyword: bool);
}

/// Port of `org.apache.lucene.analysis.tokenattributes.KeywordAttributeImpl`.
///
/// Default implementation of [`KeywordAttribute`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeywordAttributeImpl {
    keyword: bool,
}

impl KeywordAttributeImpl {
    /// Creates an attribute with keyword set to `false`.
    pub fn new() -> Self {
        Self { keyword: false }
    }
}

impl Attribute for KeywordAttributeImpl {}

impl KeywordAttribute for KeywordAttributeImpl {
    fn is_keyword(&self) -> bool {
        self.keyword
    }

    fn set_keyword(&mut self, is_keyword: bool) {
        self.keyword = is_keyword;
    }
}

impl Hash for KeywordAttributeImpl {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Matches Java's KeywordAttributeImpl.hashCode().
        state.write_i32(if self.keyword { 31 } else { 37 });
    }
}

impl AttributeImpl for KeywordAttributeImpl {
    fn as_keyword_attribute(&self) -> Option<&dyn KeywordAttribute> {
        Some(self)
    }

    fn as_keyword_attribute_mut(&mut self) -> Option<&mut dyn KeywordAttribute> {
        Some(self)
    }

    fn clear(&mut self) {
        self.keyword = false;
    }

    /// Equivalent to `KeywordAttributeImpl.copyTo(AttributeImpl)`
    /// (`KeywordAttributeImpl.java:35-38`).
    ///
    /// # Panics
    ///
    /// With Java's `ClassCastException` when `target` is not a
    /// [`KeywordAttribute`].
    fn copy_to(&self, target: &mut dyn AttributeImpl) {
        cast_target::<dyn KeywordAttribute>(
            target,
            "org.apache.lucene.analysis.tokenattributes.KeywordAttribute",
        )
        .set_keyword(self.keyword);
    }

    fn reflect_with(&self, reflector: &mut dyn AttributeReflector) {
        reflector.reflect(
            TypeId::of::<dyn KeywordAttribute>(),
            "org.apache.lucene.analysis.tokenattributes.KeywordAttribute",
            "keyword",
            &self.keyword,
        );
    }

    fn clone_box(&self) -> Box<dyn AttributeImpl> {
        Box::new(self.clone())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn attribute_interfaces(&self) -> &'static [TypeId] {
        static_type_ids![KeywordAttributeImpl, dyn KeywordAttribute]
    }

    /// Reports whether `other` carries the same keyword flag.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.KeywordAttributeImpl#equals`,
    /// which demands the exact same class rather than an `instanceof` test.
    fn equals(&self, other: &dyn AttributeImpl) -> bool {
        if same_instance(self, other) {
            return true;
        }
        match other.as_any().downcast_ref::<KeywordAttributeImpl>() {
            Some(o) => o.keyword == self.keyword,
            None => false,
        }
    }

    /// Returns `31` for a keyword and `37` otherwise.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.KeywordAttributeImpl#hashCode`.
    fn hash_code(&self) -> i32 {
        if self.keyword {
            31
        } else {
            37
        }
    }
}

// -----------------------------------------------------------------------------
// FlagsAttribute
// -----------------------------------------------------------------------------

/// Port of `org.apache.lucene.analysis.tokenattributes.FlagsAttribute`.
///
/// Passes bit flags down the tokenizer chain.
pub trait FlagsAttribute: Attribute {
    /// Returns the current flags.
    fn get_flags(&self) -> i32;

    /// Sets the flags.
    fn set_flags(&mut self, flags: i32);
}

/// Port of `org.apache.lucene.analysis.tokenattributes.FlagsAttributeImpl`.
///
/// Default implementation of [`FlagsAttribute`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct FlagsAttributeImpl {
    flags: i32,
}

impl FlagsAttributeImpl {
    /// Creates an attribute with no bits set.
    pub fn new() -> Self {
        Self { flags: 0 }
    }
}

impl Attribute for FlagsAttributeImpl {}

impl FlagsAttribute for FlagsAttributeImpl {
    fn get_flags(&self) -> i32 {
        self.flags
    }

    fn set_flags(&mut self, flags: i32) {
        self.flags = flags;
    }
}

impl AttributeImpl for FlagsAttributeImpl {
    fn as_flags_attribute(&self) -> Option<&dyn FlagsAttribute> {
        Some(self)
    }

    fn as_flags_attribute_mut(&mut self) -> Option<&mut dyn FlagsAttribute> {
        Some(self)
    }

    fn clear(&mut self) {
        self.flags = 0;
    }

    /// Equivalent to `FlagsAttributeImpl.copyTo(AttributeImpl)`
    /// (`FlagsAttributeImpl.java:63-66`).
    ///
    /// # Panics
    ///
    /// With Java's `ClassCastException` when `target` is not a
    /// [`FlagsAttribute`].
    fn copy_to(&self, target: &mut dyn AttributeImpl) {
        cast_target::<dyn FlagsAttribute>(
            target,
            "org.apache.lucene.analysis.tokenattributes.FlagsAttribute",
        )
        .set_flags(self.flags);
    }

    fn reflect_with(&self, reflector: &mut dyn AttributeReflector) {
        reflector.reflect(
            TypeId::of::<dyn FlagsAttribute>(),
            "org.apache.lucene.analysis.tokenattributes.FlagsAttribute",
            "flags",
            &self.flags,
        );
    }

    fn clone_box(&self) -> Box<dyn AttributeImpl> {
        Box::new(self.clone())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn attribute_interfaces(&self) -> &'static [TypeId] {
        static_type_ids![FlagsAttributeImpl, dyn FlagsAttribute]
    }

    /// Reports whether `other` carries the same flag bits.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.FlagsAttributeImpl#equals`.
    fn equals(&self, other: &dyn AttributeImpl) -> bool {
        if same_instance(self, other) {
            return true;
        }
        match other.as_any().downcast_ref::<FlagsAttributeImpl>() {
            Some(o) => o.flags == self.flags,
            None => false,
        }
    }

    /// Returns the flag bits, which are their own hash.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.FlagsAttributeImpl#hashCode`.
    fn hash_code(&self) -> i32 {
        self.flags
    }
}

// -----------------------------------------------------------------------------
// PayloadAttribute
// -----------------------------------------------------------------------------

/// Port of `org.apache.lucene.analysis.tokenattributes.PayloadAttribute`.
///
/// The payload of a token.
pub trait PayloadAttribute: Attribute {
    /// Returns this token's payload, if any.
    fn get_payload(&self) -> Option<&BytesRef>;

    /// Sets this token's payload.
    fn set_payload(&mut self, payload: Option<BytesRef>);
}

/// Port of `org.apache.lucene.analysis.tokenattributes.PayloadAttributeImpl`.
///
/// Default implementation of [`PayloadAttribute`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PayloadAttributeImpl {
    payload: Option<BytesRef>,
}

impl PayloadAttributeImpl {
    /// Creates an attribute with no payload.
    pub fn new() -> Self {
        Self { payload: None }
    }

    /// Creates an attribute with the given payload.
    ///
    /// Equivalent to the constructor `PayloadAttributeImpl(BytesRef)`.
    pub fn with_payload(payload: BytesRef) -> Self {
        Self {
            payload: Some(payload),
        }
    }
}

impl Attribute for PayloadAttributeImpl {}

impl PayloadAttribute for PayloadAttributeImpl {
    fn get_payload(&self) -> Option<&BytesRef> {
        self.payload.as_ref()
    }

    fn set_payload(&mut self, payload: Option<BytesRef>) {
        self.payload = payload;
    }
}

impl Clone for PayloadAttributeImpl {
    fn clone(&self) -> Self {
        Self {
            payload: self.payload.as_ref().map(BytesRef::deep_copy_of),
        }
    }
}

impl AttributeImpl for PayloadAttributeImpl {
    fn as_payload_attribute(&self) -> Option<&dyn PayloadAttribute> {
        Some(self)
    }

    fn as_payload_attribute_mut(&mut self) -> Option<&mut dyn PayloadAttribute> {
        Some(self)
    }

    fn clear(&mut self) {
        self.payload = None;
    }

    /// Equivalent to `PayloadAttributeImpl.copyTo(AttributeImpl)`
    /// (`PayloadAttributeImpl.java:82-85`).
    ///
    /// # Panics
    ///
    /// With Java's `ClassCastException` when `target` is not a
    /// [`PayloadAttribute`].
    fn copy_to(&self, target: &mut dyn AttributeImpl) {
        cast_target::<dyn PayloadAttribute>(
            target,
            "org.apache.lucene.analysis.tokenattributes.PayloadAttribute",
        )
        .set_payload(self.payload.as_ref().map(BytesRef::deep_copy_of));
    }

    fn reflect_with(&self, reflector: &mut dyn AttributeReflector) {
        reflector.reflect(
            TypeId::of::<dyn PayloadAttribute>(),
            "org.apache.lucene.analysis.tokenattributes.PayloadAttribute",
            "payload",
            &self.payload,
        );
    }

    fn clone_box(&self) -> Box<dyn AttributeImpl> {
        Box::new(self.clone())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn attribute_interfaces(&self) -> &'static [TypeId] {
        static_type_ids![PayloadAttributeImpl, dyn PayloadAttribute]
    }

    /// Reports whether `other` carries the same payload, two absent payloads
    /// counting as equal.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.PayloadAttributeImpl#equals`.
    fn equals(&self, other: &dyn AttributeImpl) -> bool {
        if same_instance(self, other) {
            return true;
        }
        match other.as_any().downcast_ref::<PayloadAttributeImpl>() {
            Some(o) => match (&o.payload, &self.payload) {
                (None, None) => true,
                (Some(theirs), Some(ours)) => theirs == ours,
                _ => false,
            },
            None => false,
        }
    }

    /// Returns the hash of the payload bytes, or `0` when there is no payload.
    ///
    /// Divergence: Java delegates to `BytesRef.hashCode()`, which hashes with
    /// `StringHelper.GOOD_FAST_HASH_SEED` — a seed randomised per JVM, so the
    /// value is not reproducible across runs. This port uses the crate's
    /// fixed-seed [`hash_bytes`],
    /// which is deterministic and never reaches a file.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.PayloadAttributeImpl#hashCode`.
    fn hash_code(&self) -> i32 {
        match &self.payload {
            Some(payload) => hash_bytes(payload.slice()),
            None => 0,
        }
    }
}

// -----------------------------------------------------------------------------
// TermToBytesRefAttribute & BytesTermAttribute
// -----------------------------------------------------------------------------

/// Port of `org.apache.lucene.analysis.tokenattributes.TermToBytesRefAttribute`.
///
/// Provides the raw bytes used for indexing a term.
pub trait TermToBytesRefAttribute: Attribute {
    /// Returns a `BytesRef` for the current term.
    fn get_bytes_ref(&self) -> BytesRef;

    /// Writes what [`get_bytes_ref`](Self::get_bytes_ref) returns into
    /// `bytes`, reusing its buffer.
    ///
    /// **This has no counterpart in Lucene 10.6.1**, whose `getBytesRef()`
    /// returns the attribute's own `BytesRef` by reference, so reading the
    /// term of every token copies nothing (`CharTermAttributeImpl.java:92-95`).
    /// The port's `get_bytes_ref` returns an owned copy; the indexing chain
    /// reads each term through this method into one buffer it keeps across
    /// tokens. The default is `get_bytes_ref()`.
    fn copy_bytes_ref_to(&self, bytes: &mut BytesRef) {
        *bytes = self.get_bytes_ref();
    }
}

/// Port of `org.apache.lucene.analysis.tokenattributes.BytesTermAttribute`.
///
/// Attribute for raw binary term bytes.
pub trait BytesTermAttribute: TermToBytesRefAttribute {
    /// Sets the term bytes.
    fn set_bytes_ref(&mut self, bytes: BytesRef);
}

/// Port of `org.apache.lucene.analysis.tokenattributes.BytesTermAttributeImpl`.
///
/// Default implementation of [`BytesTermAttribute`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct BytesTermAttributeImpl {
    bytes: Option<BytesRef>,
}

impl BytesTermAttributeImpl {
    /// Creates an attribute with no bytes.
    pub fn new() -> Self {
        Self { bytes: None }
    }

    /// Creates an attribute with the given bytes.
    pub fn with_bytes(bytes: BytesRef) -> Self {
        Self { bytes: Some(bytes) }
    }

    /// Returns the field `bytes` itself, `None` while it is Java's `null`.
    ///
    /// Equivalent to `BytesTermAttributeImpl.getBytesRef()`
    /// (`BytesTermAttributeImpl.java:37-40`), which returns the field, so
    /// that a test can check it for `null` and for identity
    /// (`assertNull`, `assertNotSame`). The
    /// [`TermToBytesRefAttribute::get_bytes_ref`] of this port answers a deep
    /// copy, and an empty `BytesRef` for `null`.
    pub fn bytes_ref_field(&self) -> Option<&BytesRef> {
        self.bytes.as_ref()
    }
}

impl Attribute for BytesTermAttributeImpl {}

impl TermToBytesRefAttribute for BytesTermAttributeImpl {
    fn get_bytes_ref(&self) -> BytesRef {
        match &self.bytes {
            Some(b) => BytesRef::deep_copy_of(b),
            None => BytesRef::default(),
        }
    }
}

impl BytesTermAttribute for BytesTermAttributeImpl {
    fn set_bytes_ref(&mut self, bytes: BytesRef) {
        self.bytes = Some(bytes);
    }
}

impl Clone for BytesTermAttributeImpl {
    fn clone(&self) -> Self {
        Self {
            bytes: self.bytes.as_ref().map(BytesRef::deep_copy_of),
        }
    }
}

impl AttributeImpl for BytesTermAttributeImpl {
    fn as_bytes_term_attribute(&self) -> Option<&dyn BytesTermAttribute> {
        Some(self)
    }

    fn as_bytes_term_attribute_mut(&mut self) -> Option<&mut dyn BytesTermAttribute> {
        Some(self)
    }

    fn as_term_to_bytes_ref_attribute(&self) -> Option<&dyn TermToBytesRefAttribute> {
        Some(self)
    }

    fn as_term_to_bytes_ref_attribute_mut(&mut self) -> Option<&mut dyn TermToBytesRefAttribute> {
        Some(self)
    }

    fn clear(&mut self) {
        self.bytes = None;
    }

    /// Equivalent to `BytesTermAttributeImpl.copyTo(AttributeImpl)`
    /// (`BytesTermAttributeImpl.java:53-56`), which casts to the class, not to
    /// the interface.
    ///
    /// # Panics
    ///
    /// With Java's `ClassCastException` when `target` is not a
    /// `BytesTermAttributeImpl`.
    fn copy_to(&self, target: &mut dyn AttributeImpl) {
        let from = target.impl_type_name();
        match target.as_any_mut().downcast_mut::<BytesTermAttributeImpl>() {
            Some(t) => t.bytes = self.bytes.as_ref().map(BytesRef::deep_copy_of),
            None => throw_class_cast(
                from,
                "org.apache.lucene.analysis.tokenattributes.BytesTermAttributeImpl",
            ),
        }
    }

    fn reflect_with(&self, reflector: &mut dyn AttributeReflector) {
        reflector.reflect(
            TypeId::of::<dyn TermToBytesRefAttribute>(),
            "org.apache.lucene.analysis.tokenattributes.TermToBytesRefAttribute",
            "bytes",
            &self.bytes,
        );
    }

    fn clone_box(&self) -> Box<dyn AttributeImpl> {
        Box::new(self.clone())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn attribute_interfaces(&self) -> &'static [TypeId] {
        static_type_ids![
            BytesTermAttributeImpl,
            dyn BytesTermAttribute,
            dyn TermToBytesRefAttribute
        ]
    }

    /// Reports whether `other` carries the same bytes, two absent values
    /// counting as equal.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.BytesTermAttributeImpl#equals`,
    /// which compares through `Objects.equals`.
    fn equals(&self, other: &dyn AttributeImpl) -> bool {
        if same_instance(self, other) {
            return true;
        }
        match other.as_any().downcast_ref::<BytesTermAttributeImpl>() {
            Some(o) => match (&self.bytes, &o.bytes) {
                (None, None) => true,
                (Some(ours), Some(theirs)) => ours == theirs,
                _ => false,
            },
            None => false,
        }
    }

    /// Returns the hash of the held bytes.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.BytesTermAttributeImpl#hashCode`,
    /// which is `Objects.hash(bytes)`: `31 * 1` plus the element's own hash, or
    /// plus zero when the element is null.
    ///
    /// Divergence: the element hash is Java's `BytesRef.hashCode()`, seeded
    /// with the per-JVM `StringHelper.GOOD_FAST_HASH_SEED`. This port uses the
    /// crate's fixed-seed [`hash_bytes`]
    /// for the same reason [`PayloadAttributeImpl`] does.
    fn hash_code(&self) -> i32 {
        let element = match &self.bytes {
            Some(bytes) => hash_bytes(bytes.slice()),
            None => 0,
        };
        31i32.wrapping_add(element)
    }
}

// -----------------------------------------------------------------------------
// SentenceAttribute
// -----------------------------------------------------------------------------

/// Port of `org.apache.lucene.analysis.tokenattributes.SentenceAttribute`.
///
/// Tracks which sentence a token belongs to.
pub trait SentenceAttribute: Attribute {
    /// Returns the sentence index for the current token.
    fn get_sentence_index(&self) -> i32;

    /// Sets the sentence index.
    fn set_sentence_index(&mut self, sentence_index: i32);
}

/// Port of `org.apache.lucene.analysis.tokenattributes.SentenceAttributeImpl`.
///
/// Default implementation of [`SentenceAttribute`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct SentenceAttributeImpl {
    index: i32,
}

impl SentenceAttributeImpl {
    /// Creates an attribute with sentence index 0.
    pub fn new() -> Self {
        Self { index: 0 }
    }
}

impl Attribute for SentenceAttributeImpl {}

impl SentenceAttribute for SentenceAttributeImpl {
    fn get_sentence_index(&self) -> i32 {
        self.index
    }

    fn set_sentence_index(&mut self, sentence_index: i32) {
        self.index = sentence_index;
    }
}

impl AttributeImpl for SentenceAttributeImpl {
    fn as_sentence_attribute(&self) -> Option<&dyn SentenceAttribute> {
        Some(self)
    }

    fn as_sentence_attribute_mut(&mut self) -> Option<&mut dyn SentenceAttribute> {
        Some(self)
    }

    fn clear(&mut self) {
        self.index = 0;
    }

    /// Equivalent to `SentenceAttributeImpl.copyTo(AttributeImpl)`
    /// (`SentenceAttributeImpl.java:61-64`).
    ///
    /// # Panics
    ///
    /// With Java's `ClassCastException` when `target` is not a
    /// [`SentenceAttribute`].
    fn copy_to(&self, target: &mut dyn AttributeImpl) {
        cast_target::<dyn SentenceAttribute>(
            target,
            "org.apache.lucene.analysis.tokenattributes.SentenceAttribute",
        )
        .set_sentence_index(self.index);
    }

    fn reflect_with(&self, reflector: &mut dyn AttributeReflector) {
        reflector.reflect(
            TypeId::of::<dyn SentenceAttribute>(),
            "org.apache.lucene.analysis.tokenattributes.SentenceAttribute",
            "sentences",
            &self.index,
        );
    }

    fn clone_box(&self) -> Box<dyn AttributeImpl> {
        Box::new(self.clone())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn attribute_interfaces(&self) -> &'static [TypeId] {
        static_type_ids![SentenceAttributeImpl, dyn SentenceAttribute]
    }

    /// Reports whether `other` carries the same sentence index.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.SentenceAttributeImpl#equals`.
    fn equals(&self, other: &dyn AttributeImpl) -> bool {
        if same_instance(self, other) {
            return true;
        }
        match other.as_any().downcast_ref::<SentenceAttributeImpl>() {
            Some(o) => o.index == self.index,
            None => false,
        }
    }

    /// Returns the sentence index, which is its own hash.
    ///
    /// Equivalent to `org.apache.lucene.analysis.tokenattributes.SentenceAttributeImpl#hashCode`.
    fn hash_code(&self) -> i32 {
        self.index
    }
}

// -----------------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------------

/// Throws the JDK's `IndexOutOfBoundsException` (from `Objects.checkIndex`
/// and `Objects.checkFromToIndex`) with `message`.
fn throw_index_out_of_bounds(message: &str) -> ! {
    crate::store::java_nio_file::throw_unchecked(
        "java.lang.IndexOutOfBoundsException",
        Some(message),
    )
}

impl std::fmt::Display for CharTermAttributeImpl {
    /// Port of `CharTermAttributeImpl.toString()`, which is
    /// `new String(termBuffer, 0, termLength)` — the term itself, with no
    /// class name and no delimiters.
    ///
    /// Note that this is *not* the reflected `key=value` rendering
    /// `AttributeImpl.toString()` would give; `CharTermAttributeImpl` overrides
    /// it precisely to print the bare term.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.term())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::attribute::{AttributeSource, AttributeValue, DefaultAttributeFactory};

    /// `CharTermAttributeImpl.charAt` checks with `Objects.checkIndex`
    /// (`CharTermAttributeImpl.java:104-107`). Measured against
    /// `lucene-core-10.5.0.jar` (`oracle/fix/LastPass.java`, case C7):
    /// `Index 5 out of bounds for length 3`.
    #[test]
    #[should_panic(expected = "Index 5 out of bounds for length 3")]
    fn char_term_char_at_has_the_jdk_message() {
        let mut term = CharTermAttributeImpl::new();
        term.append_string(Some("abc"));
        let _ = term.char_at(5);
    }

    /// As above, `subSequence` with `Objects.checkFromToIndex`
    /// (`:110-113`): `Range [2, 5) out of bounds for length 3`.
    #[test]
    #[should_panic(expected = "Range [2, 5) out of bounds for length 3")]
    fn char_term_sub_sequence_has_the_jdk_message() {
        let mut term = CharTermAttributeImpl::new();
        term.append_string(Some("abc"));
        let _ = term.sub_sequence(2, 5);
    }
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    use std::sync::Arc;

    fn hash_one<T: Hash>(value: &T) -> u64 {
        let mut hasher = DefaultHasher::new();
        value.hash(&mut hasher);
        hasher.finish()
    }

    #[test]
    fn char_term_resize_preserves_content() {
        let mut t = CharTermAttributeImpl::new();
        let content: Vec<u16> = "hello".encode_utf16().collect();
        t.copy_buffer(&content, 0, content.len());
        for i in 0..2000 {
            t.resize_buffer(i);
            assert!(t.buffer().len() >= i);
            assert_eq!(t.term(), "hello");
        }
    }

    #[test]
    fn char_term_set_length_rejects_overflow() {
        let mut t = CharTermAttributeImpl::new();
        let content: Vec<u16> = "hello".encode_utf16().collect();
        t.copy_buffer(&content, 0, content.len());
        t.set_length(5);
        // Setting length beyond buffer capacity should panic.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut t2 = CharTermAttributeImpl::new();
            let content: Vec<u16> = "hello".encode_utf16().collect();
            t2.copy_buffer(&content, 0, content.len());
            t2.set_length(t2.buffer().len() + 1);
        }));
        assert!(result.is_err());
    }

    #[test]
    fn char_term_grow_by_copy_and_append() {
        let mut t = CharTermAttributeImpl::new();
        let mut buf = "ab".to_string();
        for _ in 0..20 {
            let content: Vec<u16> = buf.encode_utf16().collect();
            t.copy_buffer(&content, 0, content.len());
            assert_eq!(t.length(), buf.chars().count());
            assert_eq!(t.term(), buf);
            buf += &buf.clone();
        }
        assert_eq!(t.length(), 1_048_576);

        let mut t = CharTermAttributeImpl::new();
        let mut buf = "ab".to_string();
        for _ in 0..20 {
            t.set_empty();
            t.append_string(Some(&buf));
            assert_eq!(t.length(), buf.chars().count());
            assert_eq!(t.term(), buf);
            buf += &t.term();
        }
        assert_eq!(t.length(), 1_048_576);

        let mut t = CharTermAttributeImpl::new();
        let mut buf = "a".to_string();
        for _ in 0..20000 {
            t.set_empty();
            t.append_string(Some(&buf));
            assert_eq!(t.length(), buf.chars().count());
            assert_eq!(t.term(), buf);
            buf.push('a');
        }
        assert_eq!(t.length(), 20000);
    }

    #[test]
    fn char_term_to_string_and_copy_buffer() {
        let chars: Vec<u16> = "aloha".encode_utf16().collect();
        let mut t = CharTermAttributeImpl::new();
        t.copy_buffer(&chars, 0, 5);
        assert_eq!(t.term(), "aloha");
        t.set_empty();
        t.append_string(Some("hi there"));
        assert_eq!(t.term(), "hi there");
    }

    #[test]
    fn char_term_clone_is_independent() {
        let mut t = CharTermAttributeImpl::new();
        let content: Vec<u16> = "hello".encode_utf16().collect();
        t.copy_buffer(&content, 0, 5);
        let buf_ptr = t.buffer().as_ptr();
        let clone = t.clone();
        assert_eq!(t.term(), clone.term());
        assert_ne!(buf_ptr, clone.buffer().as_ptr());
    }

    #[test]
    fn char_term_equals_and_hash() {
        let mut t1a = CharTermAttributeImpl::new();
        let mut t1b = CharTermAttributeImpl::new();
        let mut t2 = CharTermAttributeImpl::new();
        let c1: Vec<u16> = "hello".encode_utf16().collect();
        let c2: Vec<u16> = "hello2".encode_utf16().collect();
        t1a.copy_buffer(&c1, 0, 5);
        t1b.copy_buffer(&c1, 0, 5);
        t2.copy_buffer(&c2, 0, 6);
        assert_eq!(t1a, t1b);
        assert_ne!(t1a, t2);
        assert_ne!(t2, t1b);
        assert_eq!(hash_one(&t1a), hash_one(&t1b));
    }

    #[test]
    fn char_term_copy_to() {
        let mut t = CharTermAttributeImpl::new();
        let mut copy = CharTermAttributeImpl::new();
        t.copy_to(&mut copy);
        assert_eq!(t.term(), "");
        assert_eq!(copy.term(), "");

        let content: Vec<u16> = "hello".encode_utf16().collect();
        t.copy_buffer(&content, 0, 5);
        t.copy_to(&mut copy);
        assert_eq!(t.term(), "hello");
        assert_eq!(copy.term(), "hello");
        assert_ne!(t.buffer().as_ptr(), copy.buffer().as_ptr());
    }

    #[test]
    fn char_term_reflection() {
        let mut t = CharTermAttributeImpl::new();
        t.append_string(Some("foobar"));
        let mut entries: Vec<(TypeId, &'static str, String, String)> = Vec::new();
        t.reflect_with(&mut |type_id: TypeId,
                             name: &'static str,
                             key: &str,
                             value: &dyn AttributeValue| {
            entries.push((type_id, name, key.to_string(), format!("{:?}", value)));
        });
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].2, "term");
        assert!(entries[0].3.contains("foobar"));
        assert_eq!(entries[1].2, "bytes");
    }

    #[test]
    fn char_term_char_sequence_interface() {
        let s = "0123456789";
        let mut t = CharTermAttributeImpl::new();
        t.append_string(Some(s));
        assert_eq!(t.length(), s.encode_utf16().count());
        assert_eq!(t.sub_sequence(1, 3), "12");
        assert_eq!(t.sub_sequence(0, s.encode_utf16().count()), s);
        for (i, c) in s.encode_utf16().enumerate() {
            assert_eq!(t.char_at(i), c);
        }
    }

    /// The term buffer holds UTF-16 units, as Java's `char[]` does: a
    /// supplementary character counts 2 in `length()` and takes two
    /// `charAt` indices, and `subSequence` indexes units (Java oracle:
    /// `new CharTermAttributeImpl().append("a\uD83D\uDE00b")` has length 4,
    /// `charAt(1) == '\uD83D'`, `charAt(2) == '\uDE00'`, `subSequence(1, 3)`
    /// is the emoji).
    #[test]
    fn char_term_counts_utf16_units_like_java() {
        let mut t = CharTermAttributeImpl::new();
        t.append_string(Some("a\u{1F600}b"));
        assert_eq!(t.length(), 4);
        assert_eq!(t.char_at(0), u16::from(b'a'));
        assert_eq!(t.char_at(1), 0xD83D);
        assert_eq!(t.char_at(2), 0xDE00);
        assert_eq!(t.char_at(3), u16::from(b'b'));
        assert_eq!(t.sub_sequence(1, 3), "\u{1F600}");
        assert_eq!(t.sub_sequence(0, 4), "a\u{1F600}b");
        // `append(CharSequence, start, end)` indexes the units of `csq`.
        t.set_empty();
        t.append_string_range(Some("x\u{1F600}y"), 1, 3);
        assert_eq!(&t.buffer()[..t.length()], &[0xD83D, 0xDE00]);
        assert_eq!(t.get_bytes_ref().slice(), "\u{1F600}".as_bytes());
    }

    /// A lone surrogate stays in the buffer as Java keeps it; `getBytesRef`
    /// encodes it as U+FFFD, as `UnicodeUtil.UTF16toUTF8` does; `setLength`
    /// may cut a surrogate pair.
    #[test]
    fn char_term_keeps_lone_surrogates_like_java() {
        let mut t = CharTermAttributeImpl::new();
        t.copy_buffer(&[u16::from(b'a'), 0xD800, u16::from(b'b')], 0, 3);
        assert_eq!(t.length(), 3);
        assert_eq!(t.char_at(1), 0xD800);
        assert_eq!(t.get_bytes_ref().slice(), b"a\xEF\xBF\xBDb");
        let mut bytes = BytesRef::new(Vec::new());
        t.copy_bytes_ref_to(&mut bytes);
        assert_eq!(bytes.slice(), b"a\xEF\xBF\xBDb");

        t.set_empty();
        t.append_string(Some("\u{10400}"));
        t.set_length(1);
        assert_eq!(&t.buffer()[..t.length()], &[0xD801]);
        assert_eq!(t.get_bytes_ref().slice(), b"\xEF\xBF\xBD");
        assert_eq!(t.term_string(), "\u{FFFD}");
    }

    #[test]
    fn char_term_appendable_interface() {
        let mut t = CharTermAttributeImpl::new();
        write!(t, "{}{}", 1234, 5678).unwrap();
        t.append_char(u16::from(b'9'));
        t.append_string(Some("0"));
        t.append_string_range(Some("0123456789"), 1, 3);
        assert_eq!(t.term(), "123456789012");

        let mut t2 = CharTermAttributeImpl::new();
        t2.append_string(Some("test"));
        t.append_char_term_attribute(Some(&t2));
        assert_eq!(t.term(), "123456789012test");
    }

    #[test]
    fn char_term_exceptions() {
        let mut t = CharTermAttributeImpl::new();
        t.append_string(Some("test"));
        assert_eq!(t.term(), "test");
        assert!(std::panic::catch_unwind(|| t.char_at(4)).is_err());
        assert!(std::panic::catch_unwind(|| t.sub_sequence(0, 5)).is_err());
        assert!(std::panic::catch_unwind(|| t.sub_sequence(5, 0)).is_err());
    }

    /// `copy_bytes_ref_to` writes the bytes `get_bytes_ref` answers
    /// (`UnicodeUtil.UTF16toUTF8` of the term) for ASCII, mixed, BMP and
    /// supplementary terms, into a reused buffer that held a longer term.
    #[test]
    fn char_term_copy_bytes_ref_to_matches_get_bytes_ref() {
        let mut bytes = BytesRef::new(b"a previous and much longer term".to_vec());
        for text in [
            "lucene",
            "\u{2212}9,223,372,036,854,775,807",
            "caf\u{e9} na\u{ef}ve \u{2014} \u{4e2d}\u{6587}",
            "a\u{1f600}b\u{10ffff}",
            "",
        ] {
            let mut t = CharTermAttributeImpl::new();
            t.append_string(Some(text));
            t.copy_bytes_ref_to(&mut bytes);
            assert_eq!(bytes.slice(), t.get_bytes_ref().slice(), "{text:?}");
            assert_eq!(bytes.slice(), text.as_bytes(), "{text:?}");
            assert_eq!(bytes.offset, 0);
            assert_eq!(bytes.length, text.len());
        }
    }

    #[test]
    fn char_term_get_bytes_ref() {
        let mut t = CharTermAttributeImpl::new();
        t.append_string(Some("lucene"));
        let bytes = t.get_bytes_ref();
        assert_eq!(bytes.slice(), b"lucene");
    }

    #[test]
    fn offset_set_get_clear() {
        let mut t = OffsetAttributeImpl::new();
        assert_eq!(t.start_offset(), 0);
        assert_eq!(t.end_offset(), 0);
        t.set_offset(3, 7);
        assert_eq!(t.start_offset(), 3);
        assert_eq!(t.end_offset(), 7);
        t.clear();
        assert_eq!(t.start_offset(), 0);
        assert_eq!(t.end_offset(), 0);
    }

    #[test]
    fn offset_invalid_arguments_panic() {
        assert!(std::panic::catch_unwind(|| {
            let mut t = OffsetAttributeImpl::new();
            t.set_offset(-1, 5);
        })
        .is_err());
        assert!(std::panic::catch_unwind(|| {
            let mut t = OffsetAttributeImpl::new();
            t.set_offset(5, 3);
        })
        .is_err());
    }

    #[test]
    fn offset_copy_to_and_reflection() {
        let mut t = OffsetAttributeImpl::new();
        t.set_offset(1, 4);
        let mut copy = OffsetAttributeImpl::new();
        t.copy_to(&mut copy);
        assert_eq!(copy.start_offset(), 1);
        assert_eq!(copy.end_offset(), 4);

        let mut entries = Vec::new();
        t.reflect_with(&mut |_type_id: TypeId,
                             _name: &'static str,
                             key: &str,
                             value: &dyn AttributeValue| {
            entries.push((key.to_string(), format!("{:?}", value)));
        });
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0, "startOffset");
        assert_eq!(entries[1].0, "endOffset");
    }

    #[test]
    fn position_increment_defaults_and_end() {
        let mut t = PositionIncrementAttributeImpl::new();
        assert_eq!(t.get_position_increment(), 1);
        t.set_position_increment(5);
        assert_eq!(t.get_position_increment(), 5);
        t.clear();
        assert_eq!(t.get_position_increment(), 1);
        t.set_position_increment(3);
        t.end();
        assert_eq!(t.get_position_increment(), 0);
    }

    #[test]
    fn position_increment_negative_panics() {
        assert!(std::panic::catch_unwind(|| {
            let mut t = PositionIncrementAttributeImpl::new();
            t.set_position_increment(-1);
        })
        .is_err());
    }

    #[test]
    fn position_length_defaults() {
        let mut t = PositionLengthAttributeImpl::new();
        assert_eq!(t.get_position_length(), 1);
        t.set_position_length(3);
        assert_eq!(t.get_position_length(), 3);
        t.clear();
        assert_eq!(t.get_position_length(), 1);
    }

    #[test]
    fn position_length_invalid_panics() {
        assert!(std::panic::catch_unwind(|| {
            let mut t = PositionLengthAttributeImpl::new();
            t.set_position_length(0);
        })
        .is_err());
    }

    #[test]
    fn type_attribute_defaults_and_clear() {
        let mut t = TypeAttributeImpl::new();
        assert_eq!(t.type_value(), "word");
        t.set_type("number".to_string());
        assert_eq!(t.type_value(), "number");
        t.clear();
        assert_eq!(t.type_value(), "word");
    }

    #[test]
    fn term_frequency_defaults_and_end() {
        let mut t = TermFrequencyAttributeImpl::new();
        assert_eq!(t.get_term_frequency(), 1);
        t.set_term_frequency(7);
        assert_eq!(t.get_term_frequency(), 7);
        t.clear();
        assert_eq!(t.get_term_frequency(), 1);
        t.set_term_frequency(5);
        t.end();
        assert_eq!(t.get_term_frequency(), 1);
    }

    #[test]
    fn term_frequency_invalid_panics() {
        assert!(std::panic::catch_unwind(|| {
            let mut t = TermFrequencyAttributeImpl::new();
            t.set_term_frequency(0);
        })
        .is_err());
    }

    #[test]
    fn keyword_attribute_defaults() {
        let mut t = KeywordAttributeImpl::new();
        assert!(!t.is_keyword());
        t.set_keyword(true);
        assert!(t.is_keyword());
        t.clear();
        assert!(!t.is_keyword());
    }

    #[test]
    fn flags_attribute_defaults() {
        let mut t = FlagsAttributeImpl::new();
        assert_eq!(t.get_flags(), 0);
        t.set_flags(0b1010);
        assert_eq!(t.get_flags(), 0b1010);
        t.clear();
        assert_eq!(t.get_flags(), 0);
    }

    #[test]
    fn payload_attribute_set_get_clear_copy() {
        let mut t = PayloadAttributeImpl::with_payload(BytesRef::new(vec![1, 2, 3]));
        assert_eq!(t.get_payload().unwrap().slice(), &[1, 2, 3]);
        let mut copy = PayloadAttributeImpl::new();
        t.copy_to(&mut copy);
        assert_eq!(copy.get_payload().unwrap().slice(), &[1, 2, 3]);
        let cloned = t.clone();
        assert_eq!(cloned.get_payload().unwrap().slice(), &[1, 2, 3]);
        t.clear();
        assert!(t.get_payload().is_none());
    }

    #[test]
    fn bytes_term_attribute_set_get_clear() {
        let mut t = BytesTermAttributeImpl::with_bytes(BytesRef::new(vec![4, 5, 6]));
        assert_eq!(t.get_bytes_ref().slice(), &[4, 5, 6]);
        t.set_bytes_ref(BytesRef::new(vec![7, 8]));
        assert_eq!(t.get_bytes_ref().slice(), &[7, 8]);
        t.clear();
        assert_eq!(t.get_bytes_ref().slice(), &[] as &[u8]);
    }

    #[test]
    fn sentence_attribute_defaults() {
        let mut t = SentenceAttributeImpl::new();
        assert_eq!(t.get_sentence_index(), 0);
        t.set_sentence_index(3);
        assert_eq!(t.get_sentence_index(), 3);
        t.clear();
        assert_eq!(t.get_sentence_index(), 0);
    }

    #[test]
    fn all_defaults_reflection() {
        let mut factory = DefaultAttributeFactory::new();
        factory.register_self::<PositionIncrementAttributeImpl>();
        factory.register_self::<PositionLengthAttributeImpl>();
        factory.register_self::<FlagsAttributeImpl>();
        factory.register_self::<TypeAttributeImpl>();
        factory.register_self::<PayloadAttributeImpl>();
        factory.register_self::<KeywordAttributeImpl>();
        factory.register_self::<OffsetAttributeImpl>();
        factory.register_self::<SentenceAttributeImpl>();

        let mut source = AttributeSource::new_with_factory(Arc::new(factory));
        source
            .add_attribute::<PositionIncrementAttributeImpl>()
            .unwrap();
        source
            .add_attribute::<PositionLengthAttributeImpl>()
            .unwrap();
        source.add_attribute::<FlagsAttributeImpl>().unwrap();
        source.add_attribute::<TypeAttributeImpl>().unwrap();
        source.add_attribute::<PayloadAttributeImpl>().unwrap();
        source.add_attribute::<KeywordAttributeImpl>().unwrap();
        source.add_attribute::<OffsetAttributeImpl>().unwrap();
        source.add_attribute::<SentenceAttributeImpl>().unwrap();

        let mut entries: Vec<(String, String, String)> = Vec::new();
        source.reflect_with(&mut |_type_id: TypeId,
                                  name: &'static str,
                                  key: &str,
                                  value: &dyn AttributeValue| {
            entries.push((name.to_string(), key.to_string(), format!("{:?}", value)));
        });

        assert!(entries
            .iter()
            .any(|(_, k, v)| k == "positionIncrement" && v == "1"));
        assert!(entries
            .iter()
            .any(|(_, k, v)| k == "positionLength" && v == "1"));
        assert!(entries.iter().any(|(_, k, v)| k == "flags" && v == "0"));
        assert!(entries
            .iter()
            .any(|(_, k, v)| k == "type" && v == "\"word\""));
        assert!(entries
            .iter()
            .any(|(_, k, v)| k == "payload" && v == "None"));
        assert!(entries
            .iter()
            .any(|(_, k, v)| k == "keyword" && v == "false"));
        assert!(entries
            .iter()
            .any(|(_, k, v)| k == "startOffset" && v == "0"));
        assert!(entries.iter().any(|(_, k, v)| k == "endOffset" && v == "0"));
        assert!(entries.iter().any(|(_, k, v)| k == "sentences" && v == "0"));
    }

    #[test]
    fn attribute_source_with_char_term_attribute() {
        let mut factory = DefaultAttributeFactory::new();
        factory.register_self::<CharTermAttributeImpl>();
        let mut source = AttributeSource::new_with_factory(Arc::new(factory));
        source.add_attribute::<CharTermAttributeImpl>().unwrap();
        source
            .get_attribute_mut::<CharTermAttributeImpl>()
            .unwrap()
            .append_string(Some("token"));
        let att = source.get_attribute::<CharTermAttributeImpl>().unwrap();
        assert_eq!(att.term(), "token");
    }

    #[test]
    fn packed_token_attribute_defaults() {
        let mut factory = DefaultAttributeFactory::new();
        factory.register_self::<PackedTokenAttributeImpl>();
        let mut source = AttributeSource::new_with_factory(Arc::new(factory));
        source.add_attribute::<PackedTokenAttributeImpl>().unwrap();
        {
            let mut att = source
                .get_attribute_mut::<PackedTokenAttributeImpl>()
                .unwrap();
            att.append_string(Some("hello"));
            att.set_offset(0, 5);
            att.set_position_increment(1);
            att.set_position_length(1);
            att.set_type("ALPHANUM".to_string());
        }
        let att = source.get_attribute::<PackedTokenAttributeImpl>().unwrap();
        assert_eq!(att.term(), "hello");
        assert_eq!(att.start_offset(), 0);
        assert_eq!(att.end_offset(), 5);
        assert_eq!(att.get_position_increment(), 1);
        assert_eq!(att.get_position_length(), 1);
        assert_eq!(att.type_value(), "ALPHANUM");
    }

    #[test]
    fn packed_token_attribute_clear_and_end() {
        let mut att = PackedTokenAttributeImpl::new();
        att.append_string(Some("hello"));
        att.set_offset(0, 5);
        att.set_position_increment(2);
        att.set_position_length(3);
        att.set_type("NUM".to_string());

        att.clear();
        assert!(att.term().is_empty());
        assert_eq!(att.start_offset(), 0);
        assert_eq!(att.end_offset(), 0);
        assert_eq!(att.get_position_increment(), 1);
        assert_eq!(att.get_position_length(), 1);
        assert_eq!(att.type_value(), DEFAULT_TYPE);

        att.set_position_increment(5);
        att.end();
        assert_eq!(att.get_position_increment(), 0);
    }

    #[test]
    fn packed_token_attribute_copy_to() {
        let mut src = PackedTokenAttributeImpl::new();
        src.append_string(Some("hello"));
        src.set_offset(0, 5);
        src.set_position_increment(2);
        src.set_position_length(2);
        src.set_type("ALPHANUM".to_string());

        let mut dst = PackedTokenAttributeImpl::new();
        src.copy_to(&mut dst);

        assert_eq!(dst.term(), "hello");
        assert_eq!(dst.start_offset(), 0);
        assert_eq!(dst.end_offset(), 5);
        assert_eq!(dst.get_position_increment(), 2);
        assert_eq!(dst.get_position_length(), 2);
        assert_eq!(dst.type_value(), "ALPHANUM");
    }

    #[test]
    fn packed_token_attribute_capture_restore_state() {
        let mut factory = DefaultAttributeFactory::new();
        factory.register_self::<PackedTokenAttributeImpl>();
        let mut source = AttributeSource::new_with_factory(Arc::new(factory));
        source.add_attribute::<PackedTokenAttributeImpl>().unwrap();
        {
            let mut att = source
                .get_attribute_mut::<PackedTokenAttributeImpl>()
                .unwrap();
            att.append_string(Some("hello"));
            att.set_offset(0, 5);
            att.set_position_increment(2);
            att.set_position_length(2);
            att.set_type("ALPHANUM".to_string());
        }

        let state = source.capture_state().expect("state captured");

        {
            let mut att = source
                .get_attribute_mut::<PackedTokenAttributeImpl>()
                .unwrap();
            att.set_empty();
            att.set_offset(0, 0);
            att.set_position_increment(1);
            att.set_position_length(1);
            att.set_type(DEFAULT_TYPE.to_string());
        }

        source.restore_state(&state).expect("state restored");

        let att = source.get_attribute::<PackedTokenAttributeImpl>().unwrap();
        assert_eq!(att.term(), "hello");
        assert_eq!(att.start_offset(), 0);
        assert_eq!(att.end_offset(), 5);
        assert_eq!(att.get_position_increment(), 2);
        assert_eq!(att.get_position_length(), 2);
        assert_eq!(att.type_value(), "ALPHANUM");
    }
}
