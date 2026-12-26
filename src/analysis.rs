//! Analysis pipeline ported from `org.apache.lucene.analysis`.
//!
//! Tokenizers, token filters, analyzers, attribute sources, and the
//! character-level readers used by the pipeline live here. The API is designed
//! to mirror Lucene's `TokenStream` lifecycle while remaining safe and idiomatic
//! in Rust.

#![deny(unsafe_code)]

pub mod automaton_conversion;
pub mod caching_token_filter;
pub mod case_folding_filter;
pub mod char_array_map;
pub mod char_array_set;
pub mod character_utils;
pub mod factories;
pub mod filtering_token_filter;
pub mod graph_token_filter;
pub mod java_regex;
pub mod lower_case_filter;
#[doc(hidden)]
pub mod owned;
pub mod reusable_string_reader;
pub mod standard;
pub mod stop_filter;
pub mod tokenattributes;
pub mod wordlist_loader;

use crate::util::atomic_ref_cell::AtomicRefCell;
use std::any::Any;
use std::collections::HashMap;
use std::fmt::{Debug, Formatter};
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub use caching_token_filter::CachingTokenFilter;
pub use case_folding_filter::{new_case_folding_filter, CaseFoldingFilter, CaseFoldingFilterLogic};
pub use char_array_map::CharArrayMap;
pub use char_array_set::CharArraySet;
pub use character_utils::{
    fill, fill_buffer, new_character_buffer, to_chars, to_code_points, to_lower_case,
    to_upper_case, CharacterBuffer,
};
pub use filtering_token_filter::{
    new_filtering_token_filter, new_filtering_token_filter_with, FilteringTokenFilter,
    FilteringTokenFilterAdapter, FilteringTokenFilterLogic,
};
pub use lower_case_filter::{new_lower_case_filter, LowerCaseFilter, LowerCaseFilterLogic};
pub use reusable_string_reader::ReusableStringReader;
pub use standard::{
    new_standard_tokenizer, new_standard_tokenizer_with_factory, StandardAnalyzer,
    StandardTokenizer, StandardTokenizerLogic, StopwordAnalyzerBase, ALPHANUM,
    DEFAULT_MAX_TOKEN_LENGTH, EMOJI, HANGUL, HIRAGANA, IDEOGRAPHIC, KATAKANA,
    MAX_TOKEN_LENGTH_LIMIT, NUM, SOUTHEAST_ASIAN, TOKEN_TYPES,
};
pub use stop_filter::{make_stop_set, new_stop_filter, StopFilter, StopFilterLogic};
pub use tokenattributes::{
    BytesTermAttribute, BytesTermAttributeImpl, CharTermAttribute, CharTermAttributeImpl,
    FlagsAttribute, FlagsAttributeImpl, KeywordAttribute, KeywordAttributeImpl, OffsetAttribute,
    OffsetAttributeImpl, PackedTokenAttributeImpl, PayloadAttribute, PayloadAttributeImpl,
    PositionIncrementAttribute, PositionIncrementAttributeImpl, PositionLengthAttribute,
    PositionLengthAttributeImpl, SentenceAttribute, SentenceAttributeImpl, TermFrequencyAttribute,
    TermFrequencyAttributeImpl, TermToBytesRefAttribute, TypeAttribute, TypeAttributeImpl,
};
pub use wordlist_loader::{
    get_buffered_reader, get_lines, get_snowball_word_set, get_stem_dict, get_word_set,
    get_word_set_ignoring_comments, get_word_set_into, get_word_set_with_comment,
};

use crate::error::{LuceneError, Result};
use crate::util::atomic_ref_cell::{AtomicRef, AtomicRefMut};
use crate::util::attribute::{
    AsUnwrappable, AttributeCell, AttributeFactory, AttributeImpl, AttributeInterface,
    AttributeReflector, AttributeSource, CloseableThreadLocal, DefaultAttributeFactory,
    Unwrappable,
};
use crate::util::BytesRef;
use std::any::TypeId;
use std::marker::PhantomData;

// -----------------------------------------------------------------------------
// CharReader
// -----------------------------------------------------------------------------

/// Character-oriented input source for tokenizers.
///
/// Equivalent to `java.io.Reader`. Rust's `std::io::Read` is byte-oriented, so
/// this trait exposes the character-level operations that tokenizers need. As
/// Java's `Reader`, it hands out UTF-16 code units (`u16`, Java's `char`), so a
/// supplementary character is read as its two surrogates and may be split
/// across two reads, and a lone surrogate passes through unchanged.
pub trait CharReader: Debug + Send + Sync {
    /// Reads UTF-16 code units into `buf`, returning the number read.
    ///
    /// Equivalent to `Reader.read(char[], int, int)` over the window `buf`.
    /// A return value of `0` indicates end-of-stream, where Java's answers
    /// `-1`; callers never ask for an empty window.
    fn read(&mut self, buf: &mut [u16]) -> Result<usize>;

    /// Closes the reader and releases any resources.
    fn close(&mut self) -> Result<()>;

    /// Resets the stream to its mark.
    ///
    /// Equivalent to `Reader.reset()`, whose default throws
    /// `IOException("reset() not supported")`; a reader that supports it
    /// (`java.io.StringReader`, `MappingCharFilter` of
    /// `lucene/analysis/common`) overrides it.
    ///
    /// # Errors
    ///
    /// The default always returns Java's `IOException`, `reset() not
    /// supported`.
    fn reset(&mut self) -> Result<()> {
        Err(LuceneError::from(crate::error::LuceneErrorKind::Io(
            std::io::Error::other("reset() not supported"),
        )))
    }

    /// Returns a view of this reader as a [`CharFilter`], if it is one.
    fn as_char_filter(&self) -> Option<&dyn CharFilter> {
        None
    }

    /// Tells whether this stream supports the `mark()` operation.
    ///
    /// Equivalent to `Reader.markSupported()` of JDK 25, whose default
    /// answers `false`; a reader that supports marking overrides it.
    fn mark_supported(&self) -> bool {
        false
    }

    /// Tells whether this stream is ready to be read: `true` guarantees that
    /// the next read will not block for input.
    ///
    /// Equivalent to `Reader.ready()` of JDK 25, whose default answers
    /// `false`; a reader that knows better overrides it.
    ///
    /// # Errors
    ///
    /// Java's `IOException`; the default never raises one.
    fn ready(&mut self) -> Result<bool> {
        Ok(false)
    }
}

/// A [`CharReader`] backed by an in-memory string: `java.io.StringReader`.
#[derive(Debug)]
pub struct StringCharReader {
    chars: Vec<u16>,
    position: usize,
    /// Whether `close()` ran: JDK 25's `StringReader` then answers `read`,
    /// `ready()` and `reset()` with `IOException("Stream closed")`.
    closed: bool,
}

impl StringCharReader {
    /// Creates a reader over the UTF-16 encoding of `text`.
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            chars: text.into().encode_utf16().collect(),
            position: 0,
            closed: false,
        }
    }

    /// Creates a reader over the UTF-16 code units `units`: `new
    /// StringReader(s)` for a Java string that a Rust `str` cannot hold (one
    /// with a lone surrogate).
    pub fn from_utf16(units: impl Into<Vec<u16>>) -> Self {
        Self {
            chars: units.into(),
            position: 0,
            closed: false,
        }
    }

    /// Fails with Java's `IOException("Stream closed")` once closed.
    ///
    /// Equivalent to the private `StringReader.ensureOpen()` of JDK 25.
    fn ensure_open(&self) -> Result<()> {
        if self.closed {
            return Err(LuceneError::from(crate::error::LuceneErrorKind::Io(
                crate::store::java_nio_file::io_exception("Stream closed"),
            )));
        }
        Ok(())
    }
}

impl CharReader for StringCharReader {
    /// `StringReader.read(char[], int, int)` of JDK 25.
    ///
    /// # Errors
    ///
    /// `IOException("Stream closed")` once closed, for an empty window too.
    fn read(&mut self, buf: &mut [u16]) -> Result<usize> {
        self.ensure_open()?;
        let remaining = self.chars.len().saturating_sub(self.position);
        let n = remaining.min(buf.len());
        buf[..n].copy_from_slice(&self.chars[self.position..self.position + n]);
        self.position += n;
        Ok(n)
    }

    fn close(&mut self) -> Result<()> {
        self.closed = true;
        Ok(())
    }

    /// `StringReader.reset()`: back to the mark, which is the start of the
    /// string, as no `mark(int)` is modelled.
    ///
    /// # Errors
    ///
    /// `IOException("Stream closed")` once closed.
    fn reset(&mut self) -> Result<()> {
        self.ensure_open()?;
        self.position = 0;
        Ok(())
    }

    /// `StringReader.markSupported()` of JDK 25: `true`, open or closed.
    fn mark_supported(&self) -> bool {
        true
    }

    /// `StringReader.ready()` of JDK 25: `true` while open, even at the end
    /// of the string ("guaranteed not to block").
    ///
    /// # Errors
    ///
    /// `IOException("Stream closed")` once closed.
    fn ready(&mut self) -> Result<bool> {
        self.ensure_open()?;
        Ok(true)
    }
}

// -----------------------------------------------------------------------------
// CharFilter
// -----------------------------------------------------------------------------

/// A character-level filter that wraps another reader and can correct offsets.
///
/// Equivalent to `org.apache.lucene.analysis.CharFilter`.
pub trait CharFilter: CharReader {
    /// Corrects the current offset.
    fn correct(&self, current_off: i32) -> i32;

    /// Returns the underlying reader.
    fn input(&self) -> &dyn CharReader;

    /// Returns a mutable reference to the underlying reader.
    fn input_mut(&mut self) -> &mut dyn CharReader;

    /// Chains offset correction through nested `CharFilter`s.
    fn correct_offset(&self, current_off: i32) -> i32 {
        let corrected = self.correct(current_off);
        if let Some(filter) = self.input().as_char_filter() {
            filter.correct_offset(corrected)
        } else {
            corrected
        }
    }
}

/// A concrete [`CharFilter`] implemented by a correction function.
pub struct CharFilterFn<F> {
    input: Box<dyn CharReader>,
    correct_fn: F,
}

impl<F> Debug for CharFilterFn<F>
where
    F: Fn(i32) -> i32,
{
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CharFilterFn")
            .field("input", &self.input)
            .finish_non_exhaustive()
    }
}

impl<F> CharFilterFn<F>
where
    F: Fn(i32) -> i32 + Send + Sync + 'static,
{
    /// Creates a filter over `input` using `correct_fn` to adjust offsets.
    pub fn new(input: Box<dyn CharReader>, correct_fn: F) -> Self {
        Self { input, correct_fn }
    }
}

impl<F> CharReader for CharFilterFn<F>
where
    F: Fn(i32) -> i32 + Send + Sync + 'static,
{
    fn read(&mut self, buf: &mut [u16]) -> Result<usize> {
        self.input.read(buf)
    }

    fn close(&mut self) -> Result<()> {
        self.input.close()
    }

    fn as_char_filter(&self) -> Option<&dyn CharFilter> {
        Some(self)
    }
}

impl<F> CharFilter for CharFilterFn<F>
where
    F: Fn(i32) -> i32 + Send + Sync + 'static,
{
    fn correct(&self, current_off: i32) -> i32 {
        (self.correct_fn)(current_off)
    }

    fn input(&self) -> &dyn CharReader {
        self.input.as_ref()
    }

    fn input_mut(&mut self) -> &mut dyn CharReader {
        self.input.as_mut()
    }
}

// -----------------------------------------------------------------------------
// TokenStream
// -----------------------------------------------------------------------------

/// A stream of tokens produced by an analyzer, equivalent to
/// `org.apache.lucene.analysis.TokenStream`.
///
/// A `TokenStream` owns an [`AttributeSource`] and exposes a lifecycle:
/// `reset`, `increment_token`, `end`, `close`.
///
/// Divergence: the token-stream API is a decorator chain, so Lucene requires
/// every concrete subclass to be `final` or to declare `incrementToken` final,
/// and each of its three constructors checks that with
/// `assert assertFinal()` — a private method that reads the class's modifiers
/// reflectively (`TokenStream.java` lines 88-119). There is no port of it: the
/// check needs `java.lang.Class` reflection (`getModifiers`,
/// `isAnonymousClass`, `getMethod`, `desiredAssertionStatus`), which Rust does
/// not have, and the property it defends is already guaranteed here — Rust has
/// no implementation inheritance, so an implementor's `increment_token` cannot
/// be overridden by anything.
pub trait TokenStream: Debug + Send + Sync {
    /// Advances to the next token and updates the attributes.
    ///
    /// Returns `true` while tokens remain; `false` at end-of-stream.
    fn increment_token(&mut self) -> Result<bool>;

    /// Performs end-of-stream work after `increment_token` returns `false`.
    fn end(&mut self) -> Result<()> {
        self.attribute_source_mut().end_attributes();
        Ok(())
    }

    /// Resets the stream to a clean state before consumption.
    fn reset(&mut self) -> Result<()> {
        Ok(())
    }

    /// Releases resources associated with this stream.
    fn close(&mut self) -> Result<()> {
        Ok(())
    }

    /// Returns the shared attribute source.
    fn attribute_source(&self) -> &AttributeSource;

    /// Returns a mutable reference to the shared attribute source.
    fn attribute_source_mut(&mut self) -> &mut AttributeSource;

    /// Reflects every attribute through `reflector`.
    fn reflect_with(&self, reflector: &mut dyn AttributeReflector) {
        self.attribute_source().reflect_with(reflector);
    }

    /// Returns an unwrappable view if this stream is a wrapper.
    ///
    /// The default is `None`; [`TokenFilter`] implementations override this.
    fn as_unwrappable(&self) -> Option<&dyn Unwrappable<dyn TokenStream>> {
        None
    }

    /// Returns this stream as [`Any`], for the `instanceof` tests Java code
    /// performs on a `TokenStream`, when the implementation offers it.
    ///
    /// The default is `None`: a stream that a consumer must recognize
    /// overrides this with `Some(self)`.
    fn as_any(&self) -> Option<&dyn Any> {
        None
    }

    /// [`as_any`](Self::as_any) for a caller that changes the stream it
    /// recognizes, as `Field.tokenStream` casts `reuse` to set its value
    /// (`Field.java:472-485`).
    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        None
    }
}

impl AsUnwrappable<dyn TokenStream> for dyn TokenStream {
    fn as_unwrappable(&self) -> Option<&dyn Unwrappable<dyn TokenStream>> {
        TokenStream::as_unwrappable(self)
    }
}

/// Returns Lucene's default token attribute factory.
///
/// Equivalent to `TokenStream.DEFAULT_TOKEN_ATTRIBUTE_FACTORY`
/// (`TokenStream.java:81-83`): `AttributeFactory.getStaticImplementation` over
/// the default attribute factory with [`PackedTokenAttributeImpl`], so that
/// implementation serves every token attribute interface it implements and
/// the delegate serves the others.
pub fn default_token_attribute_factory() -> Arc<dyn AttributeFactory> {
    static FACTORY: std::sync::OnceLock<Arc<dyn AttributeFactory>> = std::sync::OnceLock::new();
    Arc::clone(FACTORY.get_or_init(|| {
        Arc::new(crate::util::attribute::get_static_implementation::<
            PackedTokenAttributeImpl,
        >(default_attribute_factory()))
    }))
}

/// Returns Lucene's default attribute factory, which creates the
/// implementation `XImpl` of each attribute interface `X`.
///
/// Equivalent to `AttributeFactory.DEFAULT_ATTRIBUTE_FACTORY`
/// (`AttributeFactory.java:56`). Java finds the class `X.getName() +
/// "Impl"` by reflection the first time an interface is asked for; Rust has
/// no reflection, so every implementation `lucene-core` defines is registered
/// up front under its interface (and under its own type, the key a
/// [`AttributeSource::add_attribute`] by implementation uses). The pairs are
/// those Java's naming rule yields: `CharTermAttribute`, `OffsetAttribute`,
/// `PositionIncrementAttribute`, `PositionLengthAttribute`, `TypeAttribute`,
/// `FlagsAttribute`, `PayloadAttribute`, `KeywordAttribute`,
/// `TermFrequencyAttribute`, `SentenceAttribute` and `BytesTermAttribute`
/// (`org.apache.lucene.analysis.tokenattributes`), `BoostAttribute` and
/// `MaxNonCompetitiveBoostAttribute` (`org.apache.lucene.search`).
/// `TermToBytesRefAttribute` has no `TermToBytesRefAttributeImpl`, so asking
/// for it fails, as Java's lookup does.
///
/// **Divergence from Lucene 10.6.1.** An attribute defined outside the crate
/// cannot be discovered; a caller registers it in its own
/// [`DefaultAttributeFactory`].
pub fn default_attribute_factory() -> Arc<dyn AttributeFactory> {
    static FACTORY: std::sync::OnceLock<Arc<dyn AttributeFactory>> = std::sync::OnceLock::new();
    Arc::clone(FACTORY.get_or_init(|| {
        use crate::search::{
            BoostAttribute, BoostAttributeImpl, MaxNonCompetitiveBoostAttribute,
            MaxNonCompetitiveBoostAttributeImpl,
        };
        use std::any::TypeId;
        use tokenattributes::{SentenceAttribute, SentenceAttributeImpl};
        let mut f = DefaultAttributeFactory::new();
        macro_rules! register {
            ($($iface:ident => $imp:ident),* $(,)?) => {
                $(
                    f.register(TypeId::of::<dyn $iface>(), $imp::default);
                    f.register_self::<$imp>();
                )*
            };
        }
        register!(
            CharTermAttribute => CharTermAttributeImpl,
            OffsetAttribute => OffsetAttributeImpl,
            PositionIncrementAttribute => PositionIncrementAttributeImpl,
            PositionLengthAttribute => PositionLengthAttributeImpl,
            TypeAttribute => TypeAttributeImpl,
            FlagsAttribute => FlagsAttributeImpl,
            PayloadAttribute => PayloadAttributeImpl,
            KeywordAttribute => KeywordAttributeImpl,
            TermFrequencyAttribute => TermFrequencyAttributeImpl,
            SentenceAttribute => SentenceAttributeImpl,
            BytesTermAttribute => BytesTermAttributeImpl,
            BoostAttribute => BoostAttributeImpl,
            MaxNonCompetitiveBoostAttribute => MaxNonCompetitiveBoostAttributeImpl,
        );
        f.register_self::<PackedTokenAttributeImpl>();
        Arc::new(f)
    }))
}

/// The message of the `IllegalStateException` Java's `ILLEGAL_STATE_READER`
/// throws on every read (`Tokenizer.java:115-118`).
const ILLEGAL_STATE_READER_MESSAGE: &str = "TokenStream contract violation: reset()/close() call missing, reset() called multiple times, or subclass does not call super.reset(). Please see Javadocs of TokenStream class for more information about the correct consuming workflow.";

/// The reader a [`Tokenizer`] holds while it has no real input: every read
/// fails with Java's contract-violation message, and closing does nothing.
///
/// Equivalent to the private `Tokenizer.ILLEGAL_STATE_READER`
/// (`Tokenizer.java:111-123`).
#[derive(Debug, Default, Clone, Copy)]
pub struct IllegalStateReader;

impl CharReader for IllegalStateReader {
    fn read(&mut self, _buf: &mut [u16]) -> Result<usize> {
        Err(LuceneError::illegal_state(ILLEGAL_STATE_READER_MESSAGE))
    }

    fn close(&mut self) -> Result<()> {
        Ok(())
    }
}

// -----------------------------------------------------------------------------
// Tokenizer
// -----------------------------------------------------------------------------

/// User-supplied tokenization logic for a [`Tokenizer`].
pub trait TokenizerLogic: Debug + Send + Sync {
    /// Produces the next token, updating `source`.
    fn increment_token(
        &mut self,
        source: &mut AttributeSource,
        reader: &mut dyn CharReader,
    ) -> Result<bool>;

    /// Called at end-of-stream.
    ///
    /// `input` is the tokenizer's current reader (`None` before `reset`),
    /// handed over so that the logic can correct the final offset with
    /// [`Tokenizer::correct_offset_of`], as a Java subclass's `end()` calls
    /// the inherited `correctOffset`.
    fn end(
        &mut self,
        _source: &mut AttributeSource,
        _input: Option<&dyn CharReader>,
    ) -> Result<()> {
        Ok(())
    }

    /// Called when the tokenizer is reset.
    fn reset(&mut self, _source: &mut AttributeSource, _reader: &mut dyn CharReader) -> Result<()> {
        Ok(())
    }

    /// Called when the tokenizer is closed, once its input has been: what a
    /// Java subclass runs after `super.close()`. It does not run when the
    /// input fails to close; see [`close_finally`](Self::close_finally).
    fn close(&mut self, _reader: &mut dyn CharReader) -> Result<()> {
        Ok(())
    }

    /// The `finally` block of the subclass's `close()`: what must run whether
    /// the rest of the close succeeds or fails.
    ///
    /// The default does nothing. [`close`](Self::close) is the code a Java
    /// subclass runs after `super.close()`, which a failed `super.close()`
    /// skips; a subclass that wraps both in `try { … } finally { … }`
    /// (`PatternTokenizer.java:143-150`) puts the block here.
    fn close_finally(&mut self) {}

    /// Called by [`Tokenizer::set_reader`] once the new reader has been
    /// accepted, before it is put in place by `reset`.
    ///
    /// The default does nothing. Lucene declares it so a test tokenizer can
    /// observe that `setReader` was reached and assert the stream's lifecycle
    /// from the inside; Rucene has no subclassing, so the hook belongs on the
    /// logic a [`Tokenizer`] is built from.
    ///
    /// Equivalent to `org.apache.lucene.analysis.Tokenizer#setReaderTestPoint`.
    fn set_reader_test_point(&mut self) -> Result<()> {
        Ok(())
    }
}

/// A boxed logic is a logic: what lets a [`Tokenizer`] hold a logic chosen at
/// run time, as the `Tokenizer` a `TokenizerFactory` creates does.
impl<T: TokenizerLogic + ?Sized> TokenizerLogic for Box<T> {
    fn increment_token(
        &mut self,
        source: &mut AttributeSource,
        reader: &mut dyn CharReader,
    ) -> Result<bool> {
        (**self).increment_token(source, reader)
    }

    fn end(&mut self, source: &mut AttributeSource, input: Option<&dyn CharReader>) -> Result<()> {
        (**self).end(source, input)
    }

    fn reset(&mut self, source: &mut AttributeSource, reader: &mut dyn CharReader) -> Result<()> {
        (**self).reset(source, reader)
    }

    fn close(&mut self, reader: &mut dyn CharReader) -> Result<()> {
        (**self).close(reader)
    }

    fn close_finally(&mut self) {
        (**self).close_finally();
    }

    fn set_reader_test_point(&mut self) -> Result<()> {
        (**self).set_reader_test_point()
    }
}

/// A `TokenStream` whose input is a [`CharReader`], equivalent to
/// `org.apache.lucene.analysis.Tokenizer`.
///
/// Java holds the private `ILLEGAL_STATE_READER` in `input` and
/// `inputPending` while no real reader is installed; here `None` stands for
/// it, and [`IllegalStateReader`] is what the logic reads from then, so that
/// a read outside the `setReader`/`reset` workflow fails exactly where and
/// how Java's does.
#[derive(Debug)]
pub struct Tokenizer<T: TokenizerLogic> {
    source: AttributeSource,
    input: Option<Box<dyn CharReader>>,
    input_pending: Option<Box<dyn CharReader>>,
    logic: T,
}

impl<T: TokenizerLogic> Tokenizer<T> {
    /// Creates a tokenizer with no input, awaiting a call to [`Self::set_reader`].
    ///
    /// The source is built over [`default_token_attribute_factory`] and holds
    /// the `CharTermAttribute`, which that factory implements with a
    /// [`PackedTokenAttributeImpl`] serving every core token attribute: what
    /// a Java subclass's fields add (`termAtt = addAttribute(...)`). A logic
    /// that adds other attributes, or adds them in its own order, builds its
    /// source and calls [`Self::with_source`].
    pub fn new(logic: T) -> Self {
        let mut tokenizer = Self::with_factory(default_token_attribute_factory(), logic);
        tokenizer
            .source
            .add_attribute_interface::<dyn CharTermAttribute>()
            .expect("INVARIANT: the default token attribute factory implements CharTermAttribute");
        tokenizer
    }

    /// Creates a tokenizer whose attributes come from `factory`.
    ///
    /// Equivalent to the constructor `Tokenizer(AttributeFactory)`. No
    /// attribute is added: the logic adds the ones it uses, as a Java
    /// subclass's field initializers do.
    pub fn with_factory(factory: Arc<dyn AttributeFactory>, logic: T) -> Self {
        Self::with_source(AttributeSource::new_with_factory(factory), logic)
    }

    /// Creates a tokenizer over a source already holding the attributes the
    /// logic uses.
    ///
    /// A Java subclass's field initializers (`termAtt =
    /// addAttribute(CharTermAttribute.class)`) run right after
    /// `Tokenizer(AttributeFactory)`; a logic that keeps its attribute handles
    /// adds them to `source` first and is then given to this constructor.
    pub fn with_source(source: AttributeSource, logic: T) -> Self {
        Self {
            source,
            input: None,
            input_pending: None,
            logic,
        }
    }

    /// Sets a new reader on the tokenizer.
    ///
    /// # Errors
    ///
    /// Returns `LuceneErrorKind::IllegalState` if the previous input has not been
    /// closed.
    pub fn set_reader(&mut self, reader: Box<dyn CharReader>) -> Result<()> {
        if self.input.is_some() {
            return Err(LuceneError::illegal_state(
                "TokenStream contract violation: close() call missing".to_string(),
            ));
        }
        self.input_pending = Some(reader);
        self.logic.set_reader_test_point()
    }

    /// Returns a reference to the tokenizer logic.
    pub fn logic(&self) -> &T {
        &self.logic
    }

    /// Returns a mutable reference to the tokenizer logic.
    pub fn logic_mut(&mut self) -> &mut T {
        &mut self.logic
    }

    /// Maps an offset in this tokenizer's output back onto the original input.
    ///
    /// When the input is a [`CharFilter`], the offset is corrected through it —
    /// and, because [`CharFilter::correct_offset`] chains, through every filter
    /// below it as well. Otherwise the offset is returned unchanged.
    ///
    /// Equivalent to `Tokenizer.correctOffset(int)`:
    ///
    /// ```text
    /// return (input instanceof CharFilter)
    ///     ? ((CharFilter) input).correctOffset(currentOff)
    ///     : currentOff;
    /// ```
    ///
    /// Before `reset()` Java's `input` is the `ILLEGAL_STATE_READER` sentinel,
    /// which is not a `CharFilter`, so the offset comes back unchanged; this
    /// port has no reader at all in that state, which answers the same.
    ///
    /// This is the offset a tokenizer must report on
    /// [`OffsetAttribute`]: the positions its
    /// scanner sees are positions in the *filtered* text, and a consumer such
    /// as a highlighter needs positions in the text the user supplied.
    pub fn correct_offset(&self, current_off: i32) -> i32 {
        Self::correct_offset_of(self.input.as_deref(), current_off)
    }

    /// [`correct_offset`](Self::correct_offset) over an explicit input.
    ///
    /// Java's `correctOffset` is a protected method of `Tokenizer` that reads
    /// the `input` field, and a subclass such as `StandardTokenizer` calls it
    /// from `incrementToken` and `end`. Here the subclass's body is a
    /// [`TokenizerLogic`], which holds no `Tokenizer`; the tokenizer hands it
    /// its input instead, and the logic corrects through this function, the
    /// body of `correctOffset` itself.
    pub fn correct_offset_of(input: Option<&dyn CharReader>, current_off: i32) -> i32 {
        match input.and_then(|reader| reader.as_char_filter()) {
            Some(filter) => filter.correct_offset(current_off),
            None => current_off,
        }
    }
}

impl<T: TokenizerLogic> TokenStream for Tokenizer<T> {
    fn increment_token(&mut self) -> Result<bool> {
        let mut illegal = IllegalStateReader;
        let reader: &mut dyn CharReader = match self.input.as_mut() {
            Some(reader) => reader.as_mut(),
            None => &mut illegal,
        };
        self.logic.increment_token(&mut self.source, reader)
    }

    /// `TokenStream.end()` — `endAttributes()` — and then the logic's own
    /// end-of-stream work, the order of a Java subclass's `end()`, which
    /// calls `super.end()` first and sets the final offset afterwards.
    fn end(&mut self) -> Result<()> {
        self.source.end_attributes();
        self.logic.end(&mut self.source, self.input.as_deref())
    }

    /// `Tokenizer.reset()`: `input = inputPending; inputPending =
    /// ILLEGAL_STATE_READER;` — which cannot fail, a missing reader being the
    /// illegal one — and then the logic's reset.
    fn reset(&mut self) -> Result<()> {
        self.input = self.input_pending.take();
        let mut illegal = IllegalStateReader;
        let reader: &mut dyn CharReader = match self.input.as_mut() {
            Some(reader) => reader.as_mut(),
            None => &mut illegal,
        };
        self.logic.reset(&mut self.source, reader)
    }

    /// `Tokenizer.close()`: `input.close(); inputPending = input =
    /// ILLEGAL_STATE_READER;` (`Tokenizer.java:64-69`), and then the logic's
    /// close, which, like a Java subclass's code after `super.close()`, sees
    /// the illegal reader.
    ///
    /// When the input fails to close, both readers stay in place and the
    /// logic's close is skipped: another `close()` closes the input again,
    /// and [`set_reader`](Tokenizer::set_reader) reports the missing close
    /// until one succeeds. The logic's `finally` block
    /// ([`TokenizerLogic::close_finally`]) runs in every case, a panic of the
    /// input or of the logic included.
    fn close(&mut self) -> Result<()> {
        let closed = catch_unwind(AssertUnwindSafe(|| {
            if let Some(reader) = self.input.as_mut() {
                reader.close()?;
            }
            self.input = None;
            self.input_pending = None;
            self.logic.close(&mut IllegalStateReader)
        }));
        self.logic.close_finally();
        closed.unwrap_or_else(|payload| resume_unwind(payload))
    }

    fn attribute_source(&self) -> &AttributeSource {
        &self.source
    }

    fn attribute_source_mut(&mut self) -> &mut AttributeSource {
        &mut self.source
    }
}

// -----------------------------------------------------------------------------
// AttributeHandle
// -----------------------------------------------------------------------------

/// The instance of the attribute interface `I` a token stream holds, kept by
/// the stream (or its consumer) across tokens.
///
/// Equivalent to a Java field such as `private final CharTermAttribute
/// termAtt = addAttribute(CharTermAttribute.class)`: the attribute is
/// resolved once, when the stream is built (or, for a consumer, when the
/// source is set), and every token is then read and written through the
/// instance itself, never through the source's attribute map. An
/// [`AttributeSource`] never replaces an implementation it registered (state
/// restoration and copying write into it), so the handle stays the source's
/// instance for the source's lifetime.
pub struct AttributeHandle<I: AttributeInterface + ?Sized> {
    cell: AttributeCell,
    _interface: PhantomData<fn() -> Box<I>>,
}

impl<I: AttributeInterface + ?Sized> AttributeHandle<I> {
    /// `addAttribute(I.class)`: the source's instance of `I`, created through
    /// its factory when missing.
    ///
    /// # Errors
    ///
    /// What the factory raises for an interface it cannot implement.
    pub fn add(source: &mut AttributeSource) -> Result<Self> {
        Ok(Self::from_cell(
            source.add_attribute_by_id(TypeId::of::<I>())?,
        ))
    }

    /// `getAttribute(I.class)`: the source's instance of `I`, or `None`.
    pub fn get(source: &AttributeSource) -> Option<Self> {
        source
            .get_attribute_by_id(TypeId::of::<I>())
            .map(Self::from_cell)
    }

    fn from_cell(cell: AttributeCell) -> Self {
        Self {
            cell,
            _interface: PhantomData,
        }
    }

    /// Borrows the instance as `I`.
    ///
    /// # Panics
    ///
    /// When the instance is borrowed mutably, or does not answer the cast to
    /// `I` it is registered for.
    #[inline]
    pub fn borrow(&self) -> AtomicRef<'_, I> {
        AtomicRef::map(self.cell.borrow(), |att| {
            I::cast(&**att).expect("INVARIANT: an implementation answers the casts it is keyed by")
        })
    }

    /// Borrows the instance mutably as `I`.
    ///
    /// # Panics
    ///
    /// When the instance is borrowed, or does not answer the cast to `I` it
    /// is registered for.
    #[inline]
    pub fn borrow_mut(&self) -> AtomicRefMut<'_, I> {
        AtomicRefMut::map(self.cell.borrow_mut(), |att| {
            I::cast_mut(&mut **att)
                .expect("INVARIANT: an implementation answers the casts it is keyed by")
        })
    }

    /// Whether `self` and `other` are the same instance.
    pub fn same_instance(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.cell, &other.cell)
    }

    /// Whether `self` and `other`, possibly of different interfaces, are
    /// provided by the same implementation instance (as the default token
    /// attribute factory's `PackedTokenAttributeImpl` provides every core
    /// token attribute).
    pub fn same_impl_as<J: AttributeInterface + ?Sized>(&self, other: &AttributeHandle<J>) -> bool {
        Arc::ptr_eq(&self.cell, &other.cell)
    }

    /// Borrows the implementation, for a crate-internal caller that reads
    /// several interfaces of one implementation (see
    /// [`same_impl_as`](Self::same_impl_as)) under one borrow, casting with
    /// [`AttributeInterface::cast`].
    ///
    /// # Panics
    ///
    /// When the instance is borrowed mutably.
    #[inline]
    pub(crate) fn borrow_impl(&self) -> AtomicRef<'_, Box<dyn AttributeImpl>> {
        self.cell.borrow()
    }

    /// Borrows the implementation mutably, for a caller that sets several
    /// interfaces of one implementation (see [`same_impl_as`](Self::same_impl_as))
    /// under one borrow, casting with [`AttributeInterface::cast_mut`].
    ///
    /// # Panics
    ///
    /// When the instance is borrowed.
    #[inline]
    pub fn borrow_impl_mut(&self) -> AtomicRefMut<'_, Box<dyn AttributeImpl>> {
        self.cell.borrow_mut()
    }
}

impl<I: AttributeInterface + ?Sized> Clone for AttributeHandle<I> {
    fn clone(&self) -> Self {
        Self::from_cell(Arc::clone(&self.cell))
    }
}

impl<I: AttributeInterface + ?Sized> Debug for AttributeHandle<I> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("AttributeHandle")
            .field(&std::any::type_name::<I>())
            .finish()
    }
}

// -----------------------------------------------------------------------------
// TokenFilter
// -----------------------------------------------------------------------------

/// User-supplied filtering logic for a [`TokenFilter`].
pub trait TokenFilterLogic: Debug + Send + Sync {
    /// Produces the next filtered token.
    fn increment_token(
        &mut self,
        source: &mut AttributeSource,
        input: &mut dyn TokenStream,
    ) -> Result<bool>;

    /// Called at end-of-stream.
    fn end(&mut self, _source: &mut AttributeSource, input: &mut dyn TokenStream) -> Result<()> {
        input.end()
    }

    /// Called when the filter is reset.
    fn reset(&mut self, _source: &mut AttributeSource, input: &mut dyn TokenStream) -> Result<()> {
        input.reset()
    }

    /// Called when the filter is closed.
    fn close(&mut self, _source: &mut AttributeSource, input: &mut dyn TokenStream) -> Result<()> {
        input.close()
    }
}

/// A `TokenStream` whose input is another `TokenStream`, equivalent to
/// `org.apache.lucene.analysis.TokenFilter`.
#[derive(Debug)]
pub struct TokenFilter<T: TokenFilterLogic> {
    source: AttributeSource,
    input: Box<dyn TokenStream>,
    logic: T,
}

impl<T: TokenFilterLogic> TokenFilter<T> {
    /// Creates a filter over the supplied input stream.
    pub fn new(input: Box<dyn TokenStream>, logic: T) -> Self {
        Self {
            source: AttributeSource::new_from(input.attribute_source()),
            input,
            logic,
        }
    }

    /// Creates a filter over `input` whose logic is built from the filter's
    /// own source.
    ///
    /// Equivalent to a Java subclass constructor: `super(in)` builds the
    /// source over the input's, then the field initializers run
    /// (`termAtt = addAttribute(CharTermAttribute.class)`). `make_logic`
    /// receives that source, adds the attributes in the subclass's order and
    /// keeps their [`AttributeHandle`]s, as Java's fields keep the instances.
    ///
    /// # Errors
    ///
    /// What `make_logic` returns, such as the factory's failure to implement
    /// an interface `addAttribute` asks for.
    pub fn with_logic(
        input: Box<dyn TokenStream>,
        make_logic: impl FnOnce(&mut AttributeSource) -> Result<T>,
    ) -> Result<Self> {
        let mut source = AttributeSource::new_from(input.attribute_source());
        let logic = make_logic(&mut source)?;
        Ok(Self {
            source,
            input,
            logic,
        })
    }

    /// Returns a reference to the filter logic.
    pub fn logic(&self) -> &T {
        &self.logic
    }

    /// Returns a mutable reference to the filter logic.
    pub fn logic_mut(&mut self) -> &mut T {
        &mut self.logic
    }
}

impl<T: TokenFilterLogic> TokenStream for TokenFilter<T> {
    fn increment_token(&mut self) -> Result<bool> {
        self.logic
            .increment_token(&mut self.source, self.input.as_mut())
    }

    fn end(&mut self) -> Result<()> {
        self.logic.end(&mut self.source, self.input.as_mut())
    }

    fn reset(&mut self) -> Result<()> {
        self.logic.reset(&mut self.source, self.input.as_mut())
    }

    fn close(&mut self) -> Result<()> {
        self.logic.close(&mut self.source, self.input.as_mut())
    }

    fn attribute_source(&self) -> &AttributeSource {
        &self.source
    }

    fn attribute_source_mut(&mut self) -> &mut AttributeSource {
        &mut self.source
    }

    fn as_unwrappable(&self) -> Option<&dyn Unwrappable<dyn TokenStream>> {
        Some(self)
    }
}

impl<T: TokenFilterLogic> Unwrappable<dyn TokenStream> for TokenFilter<T> {
    fn unwrap(&self) -> &(dyn TokenStream + 'static) {
        self.input.as_ref()
    }
}

// -----------------------------------------------------------------------------
// SharedTokenStream
// -----------------------------------------------------------------------------

/// A [`TokenStream`] wrapper around a shared, reference-counted stream.
///
/// This allows a tokenizer to be both the source of a [`TokenStreamComponents`]
/// and the input of a [`TokenFilter`] chain without giving up ownership.
#[derive(Debug)]
pub struct SharedTokenStream {
    inner: Arc<AtomicRefCell<dyn TokenStream>>,
    source: AttributeSource,
    /// The shared maps' removal count when `source` was built (see
    /// [`reuse_or_new`](Self::reuse_or_new)).
    removals: u64,
}

impl SharedTokenStream {
    /// Wraps `inner` in a stream that shares its attributes.
    pub fn new(inner: Arc<AtomicRefCell<dyn TokenStream>>) -> Self {
        let source = AttributeSource::new_from(inner.borrow().attribute_source());
        let removals = source.shared_removals();
        Self {
            inner,
            source,
            removals,
        }
    }

    /// `stream` wrapped for one more use: the wrapper `reuse` holds, taken
    /// out of the slot, when it wraps `stream` itself; otherwise a new
    /// wrapper, and `reuse` is left as it was.
    ///
    /// Java's `Field.tokenStream` returns the stream object of the
    /// analyzer's reused components itself (`Field.java:465-498`,
    /// `Analyzer.java:153-198`), so every value of a field is inverted
    /// through the one object `IndexingChain` keeps in its `tokenStream`
    /// (`IndexingChain.java:1917`); here that object is this wrapper. A reused
    /// wrapper's view of the shared attributes is first brought up to date,
    /// so it is exactly the view a new wrapper would build, or rebuilt when
    /// the attributes were removed since.
    // PERF: a new wrapper per text value cloned the attribute map of the
    // chain and dropped it after the inversion, about 3.5 % of the add phase
    // of the CLI's documents (profile of task #546, lane G).
    pub(crate) fn reuse_or_new(
        stream: Arc<AtomicRefCell<dyn TokenStream>>,
        reuse: &mut Option<Box<dyn TokenStream>>,
    ) -> Box<dyn TokenStream> {
        if let Some(wrapper) = reuse
            .as_mut()
            .and_then(|reuse| reuse.as_any_mut())
            .and_then(|any| any.downcast_mut::<SharedTokenStream>())
            .filter(|wrapper| Arc::ptr_eq(&wrapper.inner, &stream))
        {
            if !wrapper.source.sync_view_unless_emptied(wrapper.removals) {
                *wrapper = SharedTokenStream::new(stream);
            }
            return reuse.take().expect("INVARIANT: matched above");
        }
        Box::new(SharedTokenStream::new(stream))
    }
}

impl SharedTokenStream {
    /// Borrows the wrapped stream mutably, for a crate-internal consumer that
    /// calls it many times in a row (the indexing chain's token loop): what
    /// [`increment_token`](TokenStream::increment_token) borrows per call.
    ///
    /// # Panics
    ///
    /// When the wrapped stream is borrowed.
    pub(crate) fn borrow_inner_mut(&self) -> AtomicRefMut<'_, dyn TokenStream + 'static> {
        self.inner.borrow_mut()
    }
}

impl TokenStream for SharedTokenStream {
    fn increment_token(&mut self) -> Result<bool> {
        self.inner.borrow_mut().increment_token()
    }

    fn end(&mut self) -> Result<()> {
        self.inner.borrow_mut().end()
    }

    fn reset(&mut self) -> Result<()> {
        self.inner.borrow_mut().reset()
    }

    fn close(&mut self) -> Result<()> {
        self.inner.borrow_mut().close()
    }

    fn attribute_source(&self) -> &AttributeSource {
        &self.source
    }

    fn attribute_source_mut(&mut self) -> &mut AttributeSource {
        &mut self.source
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        Some(self)
    }
}

// -----------------------------------------------------------------------------
// StringTokenStream
// -----------------------------------------------------------------------------

/// Emits a single token containing a fixed string.
///
/// Equivalent to the private `Analyzer.StringTokenStream` in Lucene, and to
/// `Field.StringTokenStream`, its twin over the default token attribute
/// factory ([`new`](Self::new)). The term and offset attributes are held by
/// interface, as Java's `addAttribute(CharTermAttribute.class)` and
/// `addAttribute(OffsetAttribute.class)` fields are, whatever implementation
/// the factory chooses; the offsets count UTF-16 code units, Java's `char`s.
#[derive(Debug)]
pub struct StringTokenStream {
    source: AttributeSource,
    value: String,
    length: i32,
    used: bool,
    /// Whether this is `Field.StringTokenStream`, built by [`Self::new`];
    /// `Analyzer.StringTokenStream` ([`Self::new_with_factory`]) is a
    /// different Java class, which `Field.tokenStream` does not reuse.
    field_stream: bool,
}

impl StringTokenStream {
    /// Creates a stream that will emit `value` as a single token whose end
    /// offset is `value.length()`, over the default token attribute factory.
    ///
    /// Equivalent to `Field.StringTokenStream` (`Field.java:544-591`).
    pub fn new(value: String) -> Result<Self> {
        let length = value.encode_utf16().count() as i32;
        let mut stream = Self::new_with_factory(default_token_attribute_factory(), value, length)?;
        stream.field_stream = true;
        Ok(stream)
    }

    /// Whether this is `Field.StringTokenStream` (see [`Self::new`]).
    pub fn is_field_stream(&self) -> bool {
        self.field_stream
    }

    /// Sets the string value, whose `value.length()` is the token's end
    /// offset.
    ///
    /// Equivalent to `Field.StringTokenStream.setValue(String)`
    /// (`Field.java:559-561`).
    pub fn set_value(&mut self, value: String) {
        self.length = value.encode_utf16().count() as i32;
        self.value = value;
    }

    /// Creates a stream over `attribute_factory` that will emit `value` as a
    /// single token with the offsets `0` and `length`.
    ///
    /// Equivalent to `Analyzer.StringTokenStream(AttributeFactory, String,
    /// int)` (`Analyzer.java:513-549`).
    pub fn new_with_factory(
        attribute_factory: Arc<dyn AttributeFactory>,
        value: String,
        length: i32,
    ) -> Result<Self> {
        let mut source = AttributeSource::new_with_factory(attribute_factory);
        source.add_attribute_interface::<dyn CharTermAttribute>()?;
        source.add_attribute_interface::<dyn OffsetAttribute>()?;
        Ok(Self {
            source,
            value,
            length,
            used: true,
            field_stream: false,
        })
    }
}

impl TokenStream for StringTokenStream {
    fn increment_token(&mut self) -> Result<bool> {
        if self.used {
            return Ok(false);
        }
        self.source.clear_attributes();
        self.source
            .get_attribute_interface_mut::<dyn CharTermAttribute>()
            .expect("INVARIANT: added by the constructor")
            .append_string(Some(&self.value));
        self.source
            .get_attribute_interface_mut::<dyn OffsetAttribute>()
            .expect("INVARIANT: added by the constructor")
            .set_offset(0, self.length);
        self.used = true;
        Ok(true)
    }

    fn reset(&mut self) -> Result<()> {
        self.used = false;
        Ok(())
    }

    fn end(&mut self) -> Result<()> {
        self.source.end_attributes();
        self.source
            .get_attribute_interface_mut::<dyn OffsetAttribute>()
            .expect("INVARIANT: added by the constructor")
            .set_offset(self.length, self.length);
        Ok(())
    }

    fn attribute_source(&self) -> &AttributeSource {
        &self.source
    }

    fn attribute_source_mut(&mut self) -> &mut AttributeSource {
        &mut self.source
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        Some(self)
    }
}

// -----------------------------------------------------------------------------
// BinaryTokenStream
// -----------------------------------------------------------------------------

/// Emits a single token containing a fixed binary value.
///
/// Equivalent to the private `Field.BinaryTokenStream` in Lucene.
#[derive(Debug)]
pub struct BinaryTokenStream {
    source: AttributeSource,
    value: BytesRef,
    used: bool,
}

impl BinaryTokenStream {
    /// Creates a stream that will emit `value` as a single token.
    pub fn new(value: BytesRef) -> Result<Self> {
        let factory = default_token_attribute_factory();
        let mut source = AttributeSource::new_with_factory(factory);
        source.add_attribute::<BytesTermAttributeImpl>()?;
        Ok(Self {
            source,
            value,
            used: true,
        })
    }

    /// Sets the binary value.
    ///
    /// Equivalent to `Field.BinaryTokenStream.setValue(BytesRef)`
    /// (`Field.java:518-519`).
    pub fn set_value(&mut self, value: BytesRef) {
        self.value = value;
    }
}

impl TokenStream for BinaryTokenStream {
    fn increment_token(&mut self) -> Result<bool> {
        if self.used {
            return Ok(false);
        }
        self.source.clear_attributes();
        let mut att = self
            .source
            .get_attribute_mut::<BytesTermAttributeImpl>()
            .unwrap();
        att.set_bytes_ref(BytesRef::deep_copy_of(&self.value));
        self.used = true;
        Ok(true)
    }

    fn reset(&mut self) -> Result<()> {
        self.used = false;
        Ok(())
    }

    fn end(&mut self) -> Result<()> {
        self.source.end_attributes();
        Ok(())
    }

    fn attribute_source(&self) -> &AttributeSource {
        &self.source
    }

    fn attribute_source_mut(&mut self) -> &mut AttributeSource {
        &mut self.source
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        Some(self)
    }
}

// -----------------------------------------------------------------------------
// TokenStreamComponents
// -----------------------------------------------------------------------------

/// The outer components of a token stream: a source that accepts a reader and a
/// sink that produces tokens.
///
/// Equivalent to `Analyzer.TokenStreamComponents`.
pub struct TokenStreamComponents {
    source: Box<dyn FnMut(Box<dyn CharReader>) -> Result<()> + Send + Sync>,
    sink: Arc<AtomicRefCell<dyn TokenStream>>,
    /// The reader `Analyzer.tokenStream(String, String)` last read a string
    /// through, shared with the source as Java shares the object, so the
    /// next call reuses it (`Analyzer.java:184-198`).
    reusable_string_reader: Option<Arc<AtomicRefCell<ReusableStringReader>>>,
    /// The stream `tokenStream(String, String)` returns when the analyzer
    /// describes owned stages for these components
    /// ([`owned::OwnedTokenStream`]); set when the components are created.
    owned: Option<Arc<AtomicRefCell<owned::OwnedTokenStream>>>,
}

/// A [`CharReader`] handle to the [`ReusableStringReader`] of a
/// [`TokenStreamComponents`]: the same reader, as Java passes the
/// `ReusableStringReader` object itself to `initReader`
/// (`Analyzer.java:189`).
#[derive(Debug)]
struct SharedStringReader(Arc<AtomicRefCell<ReusableStringReader>>);

impl CharReader for SharedStringReader {
    fn read(&mut self, buf: &mut [u16]) -> Result<usize> {
        self.0.borrow_mut().read(buf)
    }

    fn close(&mut self) -> Result<()> {
        self.0.borrow_mut().close()
    }

    fn reset(&mut self) -> Result<()> {
        self.0.borrow_mut().reset()
    }

    fn mark_supported(&self) -> bool {
        self.0.borrow().mark_supported()
    }

    fn ready(&mut self) -> Result<bool> {
        self.0.borrow_mut().ready()
    }
}

impl TokenStreamComponents {
    /// Creates components from a source function and a sink stream.
    pub fn new(
        source: Box<dyn FnMut(Box<dyn CharReader>) -> Result<()> + Send + Sync>,
        sink: Arc<AtomicRefCell<dyn TokenStream>>,
    ) -> Self {
        Self {
            source,
            sink,
            reusable_string_reader: None,
            owned: None,
        }
    }

    /// Creates components from a tokenizer, which serves as both source and sink.
    ///
    /// Equivalent to the constructor `TokenStreamComponents(Tokenizer)`,
    /// `this(tokenizer::setReader, tokenizer)`.
    pub fn from_tokenizer<T: TokenizerLogic + 'static>(
        tokenizer: Arc<AtomicRefCell<Tokenizer<T>>>,
    ) -> Self {
        let sink: Arc<AtomicRefCell<dyn TokenStream>> = tokenizer.clone();
        let tokenizer_for_source = Arc::clone(&tokenizer);
        let source = Box::new(move |reader: Box<dyn CharReader>| {
            tokenizer_for_source.borrow_mut().set_reader(reader)
        });
        Self::new(source, sink)
    }

    /// Sets a new reader on the source.
    pub fn set_reader(&mut self, reader: Box<dyn CharReader>) -> Result<()> {
        (self.source)(reader)
    }

    /// Returns a shared handle to the sink token stream.
    pub fn token_stream(&self) -> Arc<AtomicRefCell<dyn TokenStream>> {
        Arc::clone(&self.sink)
    }

    /// Replaces the sink stream while keeping the source and reusable reader.
    pub fn with_sink(self, sink: Arc<AtomicRefCell<dyn TokenStream>>) -> Self {
        Self {
            source: self.source,
            sink,
            reusable_string_reader: self.reusable_string_reader,
            owned: None,
        }
    }
}

impl Debug for TokenStreamComponents {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenStreamComponents")
            .field("sink", &self.sink)
            .field("reusable_string_reader", &self.reusable_string_reader)
            .finish_non_exhaustive()
    }
}

// -----------------------------------------------------------------------------
// AnalyzerState
// -----------------------------------------------------------------------------

/// Holds the reusable state shared by all [`Analyzer`] implementations.
///
/// This mirrors the package-private fields of Lucene's `Analyzer` abstract
/// class.
#[derive(Debug)]
pub struct AnalyzerState {
    reuse_strategy: Box<dyn ReuseStrategy>,
    stored_value: CloseableThreadLocal<Option<Box<dyn Any>>>,
    closed: AtomicBool,
}

impl AnalyzerState {
    /// Creates state with the given reuse strategy.
    pub fn new(reuse_strategy: Box<dyn ReuseStrategy>) -> Self {
        Self {
            reuse_strategy,
            stored_value: CloseableThreadLocal::new(|| None),
            closed: AtomicBool::new(false),
        }
    }

    /// Returns the reuse strategy.
    pub fn reuse_strategy(&self) -> &dyn ReuseStrategy {
        self.reuse_strategy.as_ref()
    }

    /// Returns the stored-value thread local.
    pub fn stored_value(&self) -> &CloseableThreadLocal<Option<Box<dyn Any>>> {
        &self.stored_value
    }

    /// Returns whether the analyzer has been closed.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Closes the analyzer and frees thread-local resources.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.stored_value.close();
    }
}

// -----------------------------------------------------------------------------
// ReuseStrategy
// -----------------------------------------------------------------------------

/// Strategy that controls how [`TokenStreamComponents`] are reused across calls.
///
/// Equivalent to `Analyzer.ReuseStrategy`.
pub trait ReuseStrategy: Debug + Send + Sync {
    /// Gets reusable components for `field_name` (`None` for Java's `null`),
    /// if any exist.
    fn get_reusable_components(
        &self,
        state: &AnalyzerState,
        field_name: Option<&str>,
    ) -> Option<Arc<AtomicRefCell<TokenStreamComponents>>>;

    /// Stores `components` as the reusable components for `field_name`.
    fn set_reusable_components(
        &self,
        state: &AnalyzerState,
        field_name: Option<&str>,
        components: Arc<AtomicRefCell<TokenStreamComponents>>,
    );

    /// Whether one components instance serves every field (`Some(true)`, the
    /// global strategy), one per field name (`Some(false)`, the per-field
    /// strategy), or neither is known (`None`, the default). An owned chain
    /// ([`owned`]) is shared by the same fields as the components it
    /// reproduces, so that a consumer reading its attribute source sees what
    /// it sees with the shared stream.
    ///
    /// **No counterpart in Lucene 10.6.1** (rmp #679 owned chain).
    #[doc(hidden)]
    fn shares_components_across_fields(&self) -> Option<bool> {
        None
    }
}

/// Reuses the same components for every field.
///
/// Equivalent to `Analyzer.GLOBAL_REUSE_STRATEGY`.
#[derive(Debug)]
pub struct GlobalReuseStrategy;

impl ReuseStrategy for GlobalReuseStrategy {
    fn get_reusable_components(
        &self,
        state: &AnalyzerState,
        _field_name: Option<&str>,
    ) -> Option<Arc<AtomicRefCell<TokenStreamComponents>>> {
        let stored = state.stored_value().get();
        let borrow = stored.borrow();
        borrow.as_ref().and_then(|any| {
            any.downcast_ref::<Arc<AtomicRefCell<TokenStreamComponents>>>()
                .cloned()
        })
    }

    fn set_reusable_components(
        &self,
        state: &AnalyzerState,
        _field_name: Option<&str>,
        components: Arc<AtomicRefCell<TokenStreamComponents>>,
    ) {
        state.stored_value().set(Some(Box::new(components)));
    }

    fn shares_components_across_fields(&self) -> Option<bool> {
        Some(true)
    }
}

/// Reuses components per field name.
///
/// Equivalent to `Analyzer.PER_FIELD_REUSE_STRATEGY`, whose per-field
/// `HashMap` accepts the `null` field name as a key of its own (`None`).
#[derive(Debug)]
pub struct PerFieldReuseStrategy;

impl ReuseStrategy for PerFieldReuseStrategy {
    fn get_reusable_components(
        &self,
        state: &AnalyzerState,
        field_name: Option<&str>,
    ) -> Option<Arc<AtomicRefCell<TokenStreamComponents>>> {
        let stored = state.stored_value().get();
        let borrow = stored.borrow();
        borrow.as_ref().and_then(|any| {
            any.downcast_ref::<HashMap<Option<String>, Arc<AtomicRefCell<TokenStreamComponents>>>>()
                .and_then(|map| map.get(&field_name.map(str::to_string)).cloned())
        })
    }

    fn set_reusable_components(
        &self,
        state: &AnalyzerState,
        field_name: Option<&str>,
        components: Arc<AtomicRefCell<TokenStreamComponents>>,
    ) {
        let stored = state.stored_value().get();
        let mut borrow = stored.borrow_mut();
        if borrow.is_none() {
            *borrow = Some(Box::new(HashMap::<
                Option<String>,
                Arc<AtomicRefCell<TokenStreamComponents>>,
            >::new()));
        }
        if let Some(any) = borrow.as_mut() {
            if let Some(map) = any
                .downcast_mut::<HashMap<Option<String>, Arc<AtomicRefCell<TokenStreamComponents>>>>(
                )
            {
                map.insert(field_name.map(str::to_string), components);
            }
        }
    }

    fn shares_components_across_fields(&self) -> Option<bool> {
        Some(false)
    }
}

// -----------------------------------------------------------------------------
// Analyzer
// -----------------------------------------------------------------------------

/// `Analyzer.tokenStream(String, String)` (`Analyzer.java:172-190`); with
/// `use_owned`, the components' owned stream stands in for their sink when
/// the analyzer describes owned stages.
fn token_stream_from_str_impl<A: Analyzer + ?Sized>(
    analyzer: &A,
    field_name: Option<&str>,
    text: &str,
    use_owned: bool,
) -> Result<Arc<AtomicRefCell<dyn TokenStream>>> {
    if analyzer.analyzer_state().is_closed() {
        return Err(LuceneError::already_closed(
            "this Analyzer is closed".to_string(),
        ));
    }
    let components = analyzer
        .analyzer_state()
        .reuse_strategy()
        .get_reusable_components(analyzer.analyzer_state(), field_name);
    // PERF: the components' reader is reused, as Java reuses it
    // (`Analyzer.java:184-188`), and its buffer with it. It is taken out of
    // the components, under the one borrow that looks for the owned stream,
    // and put back with the new input below (rmp #786).
    let mut str_reader = None;
    if let Some(c) = &components {
        let mut c = c.borrow_mut();
        // rmp #679/#682: the components' owned stream, when the analyzer
        // describes owned stages ([`owned::OwnedTokenStream`]).
        if let Some(owned) = c.owned.as_ref().filter(|_| use_owned).cloned() {
            drop(c);
            owned.borrow_mut().set_text(text)?;
            return Ok(owned);
        }
        str_reader = c.reusable_string_reader.take();
    }
    let str_reader =
        str_reader.unwrap_or_else(|| Arc::new(AtomicRefCell::new(ReusableStringReader::new())));
    str_reader.borrow_mut().set_value(text);
    let reader = analyzer.init_reader(
        field_name,
        Box::new(SharedStringReader(Arc::clone(&str_reader))),
    );
    let components = match components {
        Some(c) => c,
        None => {
            let c = owned::new_reusable_components(analyzer, field_name)?;
            analyzer
                .analyzer_state()
                .reuse_strategy()
                .set_reusable_components(analyzer.analyzer_state(), field_name, Arc::clone(&c));
            c
        }
    };
    if use_owned {
        if let Some(owned) = components.borrow().owned.clone() {
            // New components: `initReader` returned the reader unchanged (the
            // contract of `owned_stages`), so the owned stream takes the text.
            owned.borrow_mut().set_text(text)?;
            return Ok(owned);
        }
    }
    // PERF: one borrow for the reader and the stream (rmp #679).
    let mut components = components.borrow_mut();
    let outcome = components.set_reader(reader);
    components.reusable_string_reader = Some(str_reader);
    outcome?;
    Ok(components.token_stream())
}

/// The stream `Analyzer.tokenStream(String, String)` returns through the
/// components' shared sink, never their owned stream: the reference of the
/// owned-stream identity tests.
///
/// # Errors
///
/// What `tokenStream` raises.
#[doc(hidden)]
pub fn shared_token_stream_from_str(
    analyzer: &dyn Analyzer,
    field_name: Option<&str>,
    text: &str,
) -> Result<Arc<AtomicRefCell<dyn TokenStream>>> {
    token_stream_from_str_impl(analyzer, field_name, text, false)
}

/// Builds [`TokenStream`]s that analyze text, equivalent to
/// `org.apache.lucene.analysis.Analyzer`.
///
/// Implementors supply an [`AnalyzerState`] and override [`create_components`](Analyzer::create_components)
/// to define the analysis pipeline. All other methods have default
/// implementations that match Lucene's defaults.
pub trait Analyzer: Debug + Send + Sync {
    /// Returns the shared state for this analyzer.
    fn analyzer_state(&self) -> &AnalyzerState;

    /// Returns the binary name of the Lucene class this analyzer ports.
    ///
    /// Stands in for `getClass().getName()`, which Rust cannot answer: there is
    /// no runtime class object, and `std::any::type_name` names the Rust type,
    /// not the Java one. `LiveIndexWriterConfig.toString()` prints the
    /// analyzer's class name, so the name has to be carried by the type itself.
    ///
    /// There is no default: Java has no analyzer whose class is unknown, so
    /// every implementor states its own.
    fn java_class_name(&self) -> &'static str;

    /// Returns the analyzer's `toString()`.
    ///
    /// `Analyzer` declares no `toString()`, so `java.lang.Object`'s applies:
    /// the binary class name ([`java_class_name`](Self::java_class_name)),
    /// `@`, and the identity hash in hexadecimal, rendered by
    /// [`java_object_to_string`](crate::index::index_reader::java_object_to_string),
    /// which declares the divergence of the digits. An analyzer whose Java
    /// class overrides `toString()` overrides this method with that text.
    fn analyzer_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string(self.java_class_name(), self)
    }

    /// This analyzer as [`Any`], for a crate-internal static fast path over a
    /// core analyzer type; `None` (the default) keeps every consumer on the
    /// generic path.
    ///
    /// **No counterpart in Lucene 10.6.1**: a hidden devirtualisation hook,
    /// as the other hot traits' `as_any` (rmp #679 ownership prototype).
    #[doc(hidden)]
    fn as_any(&self) -> Option<&dyn Any> {
        None
    }

    /// This analyzer's components for `field_name` as owned stages (see
    /// [`owned`]), or `None` (the default) for an analyzer whose consumers
    /// use the shared stream. An implementation that answers must describe
    /// exactly the tokenizer and filters `create_components(field_name)`
    /// builds, with the analyzer's current settings, and no `init_reader`.
    ///
    /// **No counterpart in Lucene 10.6.1** (rmp #679 owned chain).
    #[doc(hidden)]
    fn owned_stages(&self, _field_name: Option<&str>) -> Option<Result<owned::OwnedStages>> {
        None
    }

    /// Creates a new [`TokenStreamComponents`] instance for `field_name`.
    ///
    /// Equivalent to `Analyzer.createComponents(String)`. An unchecked
    /// exception Java's implementation throws propagates out of `tokenStream`
    /// before the components are stored for reuse; the error returned here
    /// does the same.
    ///
    /// # Errors
    ///
    /// Returns what the implementation's construction of the components
    /// raises.
    fn create_components(&self, field_name: Option<&str>) -> Result<TokenStreamComponents>;

    /// Wraps `input` with normalization filters.
    ///
    /// The default returns `input` unchanged.
    fn normalize_token_stream(
        &self,
        _field_name: Option<&str>,
        input: Box<dyn TokenStream>,
    ) -> Box<dyn TokenStream> {
        input
    }

    /// Applies char filters before tokenization.
    ///
    /// The default returns `reader` unchanged.
    fn init_reader(
        &self,
        _field_name: Option<&str>,
        reader: Box<dyn CharReader>,
    ) -> Box<dyn CharReader> {
        reader
    }

    /// Applies char filters before normalization.
    ///
    /// The default returns `reader` unchanged.
    fn init_reader_for_normalization(
        &self,
        _field_name: Option<&str>,
        reader: Box<dyn CharReader>,
    ) -> Box<dyn CharReader> {
        reader
    }

    /// Returns the attribute factory for `field_name`.
    ///
    /// The default returns [`default_token_attribute_factory`].
    fn attribute_factory(&self, _field_name: Option<&str>) -> Arc<dyn AttributeFactory> {
        default_token_attribute_factory()
    }

    /// Returns the position increment gap for multi-valued fields.
    ///
    /// The default returns `0`.
    fn get_position_increment_gap(&self, _field_name: Option<&str>) -> i32 {
        0
    }

    /// Returns the offset gap for multi-valued fields.
    ///
    /// The default returns `1`.
    fn get_offset_gap(&self, _field_name: Option<&str>) -> i32 {
        1
    }

    /// Returns a token stream for `field_name` tokenizing the contents of `reader`.
    ///
    /// Equivalent to `Analyzer.tokenStream(String, Reader)` with a non-`null`
    /// field name; see
    /// [`token_stream_nullable_field`](Self::token_stream_nullable_field).
    fn token_stream(
        &self,
        field_name: &str,
        reader: Box<dyn CharReader>,
    ) -> Result<Arc<AtomicRefCell<dyn TokenStream>>> {
        self.token_stream_nullable_field(Some(field_name), reader)
    }

    /// Returns a token stream for `field_name` (`None` for Java's `null`)
    /// tokenizing the contents of `reader`.
    ///
    /// Equivalent to `Analyzer.tokenStream(String, Reader)`
    /// (`Analyzer.java:139-150`): the field name, `null` included, is handed
    /// as is to the reuse strategy, `initReader` and `createComponents`.
    fn token_stream_nullable_field(
        &self,
        field_name: Option<&str>,
        reader: Box<dyn CharReader>,
    ) -> Result<Arc<AtomicRefCell<dyn TokenStream>>> {
        if self.analyzer_state().is_closed() {
            return Err(LuceneError::already_closed(
                "this Analyzer is closed".to_string(),
            ));
        }
        let components = self
            .analyzer_state()
            .reuse_strategy()
            .get_reusable_components(self.analyzer_state(), field_name);
        let reader = self.init_reader(field_name, reader);
        let components = match components {
            Some(c) => c,
            None => {
                let c = owned::new_reusable_components(self, field_name)?;
                self.analyzer_state()
                    .reuse_strategy()
                    .set_reusable_components(self.analyzer_state(), field_name, Arc::clone(&c));
                c
            }
        };
        {
            let mut components = components.borrow_mut();
            components.set_reader(reader)?;
        }
        let stream = components.borrow().token_stream();
        Ok(stream)
    }

    /// Returns a token stream for `field_name` tokenizing `text`.
    ///
    /// Equivalent to `Analyzer.tokenStream(String, String)` with a non-`null`
    /// field name; see
    /// [`token_stream_from_str_nullable_field`](Self::token_stream_from_str_nullable_field).
    fn token_stream_from_str(
        &self,
        field_name: &str,
        text: &str,
    ) -> Result<Arc<AtomicRefCell<dyn TokenStream>>> {
        self.token_stream_from_str_nullable_field(Some(field_name), text)
    }

    /// Returns a token stream for `field_name` (`None` for Java's `null`)
    /// tokenizing `text`.
    ///
    /// Equivalent to `Analyzer.tokenStream(String, String)`
    /// (`Analyzer.java:172-190`).
    ///
    /// **Divergence from Lucene 10.6.1 (declared, user decision 2026-11-18).**
    /// Java hands the tokenizer the components' own `ReusableStringReader` on
    /// every call (`Analyzer.java:183-200, 275-277`), so no object is created per
    /// value. This port reuses the same reader and its buffer, but wraps the
    /// shared handle in a new `Box<SharedStringReader>` on every call, because the
    /// tokenizer owns its `Box<dyn CharReader>` and frees it when it closes;
    /// returning it would need a trait method or a shared reader type Lucene does
    /// not have. Measured cost: at most 2.00 % of the allocation calls of an
    /// indexing workload, about 0.012 % of its instructions, no measurable time.
    fn token_stream_from_str_nullable_field(
        &self,
        field_name: Option<&str>,
        text: &str,
    ) -> Result<Arc<AtomicRefCell<dyn TokenStream>>> {
        token_stream_from_str_impl(self, field_name, text, true)
    }

    /// Normalizes `text` to the representation it would have in the index.
    ///
    /// Equivalent to `Analyzer.normalize(String, String)`
    /// (`Analyzer.java:213-264`), which reads no reuse state, so it works on
    /// a closed analyzer as well.
    ///
    /// # Errors
    ///
    /// `IllegalStateException` when the normalization token stream produces
    /// no token or more than one, naming the analyzer's `toString()`, and
    /// `IllegalStateException("Normalization threw an unexpected exception",
    /// e)` around an `IOException` `e`; any other failure propagates.
    fn normalize(&self, field_name: &str, text: &str) -> Result<BytesRef> {
        self.normalize_nullable_field(Some(field_name), text)
    }

    /// Normalizes `text` for `field_name` (`None` for Java's `null`).
    ///
    /// Equivalent to `Analyzer.normalize(String, String)`
    /// (`Analyzer.java:213-264`): the field name, `null` included, is handed
    /// as is to `initReaderForNormalization`, `attributeFactory` and
    /// `normalize(String, TokenStream)`. See [`normalize`](Self::normalize)
    /// for the errors.
    ///
    /// # Errors
    ///
    /// As [`normalize`](Self::normalize).
    fn normalize_nullable_field(&self, field_name: Option<&str>, text: &str) -> Result<BytesRef> {
        // `catch (IOException e) { throw new IllegalStateException(
        // "Normalization threw an unexpected exception", e); }`, around the
        // char filters and around the token stream.
        let wrap_io = |error: LuceneError| {
            if error.is_io_exception() {
                LuceneError::illegal_state_with_cause(
                    "Normalization threw an unexpected exception",
                    Arc::new(error),
                )
            } else {
                error
            }
        };

        // Apply char filters and read the filtered text into a string.
        // The `StringReader` of Java's try-with-resources is moved into the
        // char filters here, so closing them closes it.
        let mut reader =
            self.init_reader_for_normalization(field_name, Box::new(StringCharReader::new(text)));
        let filtered_text = crate::util::IOUtils::try_with_resource(
            &mut reader,
            |reader| {
                let mut buffer = [0u16; 64];
                let mut builder = Vec::new();
                loop {
                    let n = reader.read(&mut buffer)?;
                    if n == 0 {
                        break;
                    }
                    builder.extend_from_slice(&buffer[..n]);
                }
                // A Rust `String` cannot hold a lone surrogate, which becomes
                // U+FFFD (see `utf16_to_string`).
                Ok(character_utils::utf16_to_string(&builder))
            },
            |reader| reader.close(),
        )
        .map_err(wrap_io)?;

        (|| -> Result<BytesRef> {
            let attribute_factory = self.attribute_factory(field_name);
            let string_stream = Box::new(StringTokenStream::new_with_factory(
                attribute_factory,
                filtered_text,
                text.encode_utf16().count() as i32,
            )?);
            let mut token_stream = self.normalize_token_stream(field_name, string_stream);
            crate::util::IOUtils::try_with_resource(&mut token_stream, |token_stream| {
            token_stream
                .attribute_source_mut()
                .add_attribute_interface::<dyn TermToBytesRefAttribute>()?;

            token_stream.reset()?;
            if !token_stream.increment_token()? {
                return Err(LuceneError::illegal_state(format!(
                    "The normalization token stream is expected to produce exactly 1 token, but got 0 for analyzer {} and input \"{}\"",
                    self.analyzer_to_string(),
                    text
                )));
            }
            let term = token_stream
                .attribute_source()
                .get_attribute_interface::<dyn TermToBytesRefAttribute>()
                .expect("INVARIANT: added above")
                .get_bytes_ref();
            let term = BytesRef::deep_copy_of(&term);
            if token_stream.increment_token()? {
                return Err(LuceneError::illegal_state(format!(
                    "The normalization token stream is expected to produce exactly 1 token, but got 2+ for analyzer {} and input \"{}\"",
                    self.analyzer_to_string(),
                    text
                )));
            }
            token_stream.end()?;
            Ok(term)
            }, |token_stream| token_stream.close())
        })()
        .map_err(wrap_io)
    }

    /// Closes the analyzer and releases reusable components.
    fn close(&self) {
        self.analyzer_state().close();
    }
}

// -----------------------------------------------------------------------------
// AnalyzerWrapper
// -----------------------------------------------------------------------------

/// Customizable behavior for an [`AnalyzerWrapper`].
///
/// Equivalent to the abstract parts of `AnalyzerWrapper`.
pub trait AnalyzerWrapperLogic: Debug + Send + Sync {
    /// Returns the analyzer to delegate to for `field_name`.
    fn get_wrapped_analyzer(&self, field_name: Option<&str>) -> &dyn Analyzer;

    /// The wrapper's position increment gap for `field_name`.
    ///
    /// Equivalent to `AnalyzerWrapper.getPositionIncrementGap(String)`
    /// (`AnalyzerWrapper.java:129-132`), which a subclass may override
    /// (LUCENE-5324); the default asks the wrapped analyzer.
    fn get_position_increment_gap(&self, field_name: Option<&str>) -> i32 {
        self.get_wrapped_analyzer(field_name)
            .get_position_increment_gap(field_name)
    }

    /// The wrapper's offset gap for `field_name`.
    ///
    /// Equivalent to `AnalyzerWrapper.getOffsetGap(String)`
    /// (`AnalyzerWrapper.java:134-137`), which a subclass may override
    /// (LUCENE-5324); the default asks the wrapped analyzer.
    fn get_offset_gap(&self, field_name: Option<&str>) -> i32 {
        self.get_wrapped_analyzer(field_name)
            .get_offset_gap(field_name)
    }

    /// Wraps the components produced by the wrapped analyzer.
    ///
    /// The default returns `components` unchanged.
    fn wrap_components(
        &self,
        _field_name: Option<&str>,
        components: TokenStreamComponents,
    ) -> TokenStreamComponents {
        components
    }

    /// Wraps the token stream used for normalization.
    ///
    /// The default returns `input` unchanged.
    fn wrap_token_stream_for_normalization(
        &self,
        _field_name: Option<&str>,
        input: Box<dyn TokenStream>,
    ) -> Box<dyn TokenStream> {
        input
    }

    /// Wraps the reader passed to the wrapped analyzer.
    ///
    /// The default returns `reader` unchanged.
    fn wrap_reader(
        &self,
        _field_name: Option<&str>,
        reader: Box<dyn CharReader>,
    ) -> Box<dyn CharReader> {
        reader
    }

    /// Wraps the reader passed to the wrapped analyzer for normalization.
    ///
    /// The default returns `reader` unchanged.
    fn wrap_reader_for_normalization(
        &self,
        _field_name: Option<&str>,
        reader: Box<dyn CharReader>,
    ) -> Box<dyn CharReader> {
        reader
    }
}

/// An analyzer that wraps another analyzer and can alter its components or
/// readers.
///
/// Equivalent to `org.apache.lucene.analysis.AnalyzerWrapper`.
#[derive(Debug)]
pub struct AnalyzerWrapper {
    state: AnalyzerState,
    logic: Box<dyn AnalyzerWrapperLogic>,
}

impl AnalyzerWrapper {
    /// Creates a wrapper using `logic` and `reuse_strategy`.
    pub fn new(
        logic: Box<dyn AnalyzerWrapperLogic>,
        reuse_strategy: Box<dyn ReuseStrategy>,
    ) -> Self {
        Self {
            state: AnalyzerState::new(reuse_strategy),
            logic,
        }
    }
}

impl Analyzer for AnalyzerWrapper {
    fn analyzer_state(&self) -> &AnalyzerState {
        &self.state
    }

    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.analysis.AnalyzerWrapper"
    }

    fn create_components(&self, field_name: Option<&str>) -> Result<TokenStreamComponents> {
        let wrapped = self.logic.get_wrapped_analyzer(field_name);
        let components = wrapped.create_components(field_name)?;
        Ok(self.logic.wrap_components(field_name, components))
    }

    fn normalize_token_stream(
        &self,
        field_name: Option<&str>,
        input: Box<dyn TokenStream>,
    ) -> Box<dyn TokenStream> {
        let wrapped = self.logic.get_wrapped_analyzer(field_name);
        let normalized = wrapped.normalize_token_stream(field_name, input);
        self.logic
            .wrap_token_stream_for_normalization(field_name, normalized)
    }

    fn init_reader(
        &self,
        field_name: Option<&str>,
        reader: Box<dyn CharReader>,
    ) -> Box<dyn CharReader> {
        let wrapped = self.logic.get_wrapped_analyzer(field_name);
        wrapped.init_reader(field_name, self.logic.wrap_reader(field_name, reader))
    }

    fn init_reader_for_normalization(
        &self,
        field_name: Option<&str>,
        reader: Box<dyn CharReader>,
    ) -> Box<dyn CharReader> {
        let wrapped = self.logic.get_wrapped_analyzer(field_name);
        wrapped.init_reader_for_normalization(
            field_name,
            self.logic.wrap_reader_for_normalization(field_name, reader),
        )
    }

    fn attribute_factory(&self, field_name: Option<&str>) -> Arc<dyn AttributeFactory> {
        self.logic
            .get_wrapped_analyzer(field_name)
            .attribute_factory(field_name)
    }

    fn get_position_increment_gap(&self, field_name: Option<&str>) -> i32 {
        self.logic.get_position_increment_gap(field_name)
    }

    fn get_offset_gap(&self, field_name: Option<&str>) -> i32 {
        self.logic.get_offset_gap(field_name)
    }
}

// -----------------------------------------------------------------------------
// DelegatingAnalyzerWrapper
// -----------------------------------------------------------------------------

/// Customizable behavior for a [`DelegatingAnalyzerWrapper`].
pub trait DelegatingAnalyzerWrapperLogic: Debug + Send + Sync {
    /// Returns the analyzer to delegate to for `field_name`.
    fn get_wrapped_analyzer(&self, field_name: Option<&str>) -> &dyn Analyzer;

    /// The wrapper's position increment gap for `field_name`.
    ///
    /// Equivalent to `AnalyzerWrapper.getPositionIncrementGap(String)`
    /// (`AnalyzerWrapper.java:129-132`), which a subclass may override
    /// (LUCENE-5324); the default asks the wrapped analyzer.
    fn get_position_increment_gap(&self, field_name: Option<&str>) -> i32 {
        self.get_wrapped_analyzer(field_name)
            .get_position_increment_gap(field_name)
    }

    /// The wrapper's offset gap for `field_name`.
    ///
    /// Equivalent to `AnalyzerWrapper.getOffsetGap(String)`
    /// (`AnalyzerWrapper.java:134-137`), which a subclass may override
    /// (LUCENE-5324); the default asks the wrapped analyzer.
    fn get_offset_gap(&self, field_name: Option<&str>) -> i32 {
        self.get_wrapped_analyzer(field_name)
            .get_offset_gap(field_name)
    }
}

/// The reuse strategy of a [`DelegatingAnalyzerWrapper`]: for the wrapper
/// itself it delegates to the reuse strategy of the wrapped analyzer, for any
/// other analyzer to the fallback strategy.
///
/// Equivalent to the private `DelegatingAnalyzerWrapper.DelegatingReuseStrategy`
/// (`DelegatingAnalyzerWrapper.java:72-102`).
///
/// Java's `analyzer == wrapper` test compares the analyzer passed in with the
/// wrapper the strategy was built for. A Rust strategy is owned by exactly one
/// [`AnalyzerState`] — the wrapper's — so the same identity is "the state whose
/// reuse strategy is this strategy"; the wrapper's subclass logic, which
/// Java reaches through `wrapper.getWrappedAnalyzer`, is shared with it.
#[derive(Debug)]
pub(crate) struct DelegatingReuseStrategy {
    /// `wrapper.getWrappedAnalyzer`, the subclass logic of the wrapper.
    logic: Arc<dyn DelegatingAnalyzerWrapperLogic>,
    /// `fallbackStrategy`, used when the analyzer is not the wrapper.
    fallback_strategy: Box<dyn ReuseStrategy>,
}

impl DelegatingReuseStrategy {
    /// Java's `analyzer == wrapper`: whether `state` is the state that owns
    /// this strategy, which is the wrapper's.
    fn is_wrapper(&self, state: &AnalyzerState) -> bool {
        std::ptr::addr_eq(
            state.reuse_strategy() as *const dyn ReuseStrategy,
            self as *const Self,
        )
    }
}

impl ReuseStrategy for DelegatingReuseStrategy {
    /// Equivalent to `DelegatingReuseStrategy.getReusableComponents(Analyzer, String)`
    /// (`DelegatingAnalyzerWrapper.java:84-92`).
    fn get_reusable_components(
        &self,
        state: &AnalyzerState,
        field_name: Option<&str>,
    ) -> Option<Arc<AtomicRefCell<TokenStreamComponents>>> {
        if self.is_wrapper(state) {
            let wrapped_analyzer = self.logic.get_wrapped_analyzer(field_name);
            let wrapped_state = wrapped_analyzer.analyzer_state();
            wrapped_state
                .reuse_strategy()
                .get_reusable_components(wrapped_state, field_name)
        } else {
            self.fallback_strategy
                .get_reusable_components(state, field_name)
        }
    }

    /// Equivalent to `DelegatingReuseStrategy.setReusableComponents(Analyzer, String,
    /// TokenStreamComponents)` (`DelegatingAnalyzerWrapper.java:91-101`).
    fn set_reusable_components(
        &self,
        state: &AnalyzerState,
        field_name: Option<&str>,
        components: Arc<AtomicRefCell<TokenStreamComponents>>,
    ) {
        if self.is_wrapper(state) {
            let wrapped_analyzer = self.logic.get_wrapped_analyzer(field_name);
            let wrapped_state = wrapped_analyzer.analyzer_state();
            wrapped_state.reuse_strategy().set_reusable_components(
                wrapped_state,
                field_name,
                components,
            );
        } else {
            self.fallback_strategy
                .set_reusable_components(state, field_name, components);
        }
    }
}

/// The [`AnalyzerWrapperLogic`] a [`DelegatingAnalyzerWrapper`] gives its
/// [`AnalyzerWrapper`]: the subclass's `getWrappedAnalyzer` and gap overrides,
/// with the four `wrap*` hooks left at their `AnalyzerWrapper` defaults, which
/// is what Java's `final` overrides of them pin
/// (`DelegatingAnalyzerWrapper.java:52-74`).
#[derive(Debug)]
struct DelegatingWrapperLogic(Arc<dyn DelegatingAnalyzerWrapperLogic>);

impl AnalyzerWrapperLogic for DelegatingWrapperLogic {
    fn get_wrapped_analyzer(&self, field_name: Option<&str>) -> &dyn Analyzer {
        self.0.get_wrapped_analyzer(field_name)
    }

    fn get_position_increment_gap(&self, field_name: Option<&str>) -> i32 {
        self.0.get_position_increment_gap(field_name)
    }

    fn get_offset_gap(&self, field_name: Option<&str>) -> i32 {
        self.0.get_offset_gap(field_name)
    }
}

/// An analyzer wrapper that delegates all work to another analyzer without
/// wrapping components or readers, and reuses the wrapped analyzer's
/// components through the wrapped analyzer's own reuse strategy.
///
/// Equivalent to `org.apache.lucene.analysis.DelegatingAnalyzerWrapper`, an
/// `AnalyzerWrapper` subclass: this type is built on an [`AnalyzerWrapper`]
/// whose reuse strategy is a `DelegatingReuseStrategy`.
#[derive(Debug)]
pub struct DelegatingAnalyzerWrapper {
    /// The `AnalyzerWrapper` superclass state and behaviour.
    inner: AnalyzerWrapper,
}

impl DelegatingAnalyzerWrapper {
    /// Creates a delegating wrapper; `fallback_strategy` is used when the
    /// reuse strategy is asked about an analyzer other than this wrapper.
    ///
    /// Equivalent to `DelegatingAnalyzerWrapper(ReuseStrategy)`
    /// (`DelegatingAnalyzerWrapper.java:45-49`):
    /// `super(new DelegatingReuseStrategy(fallbackStrategy))`.
    pub fn new(
        fallback_strategy: Box<dyn ReuseStrategy>,
        logic: Box<dyn DelegatingAnalyzerWrapperLogic>,
    ) -> Self {
        let logic: Arc<dyn DelegatingAnalyzerWrapperLogic> = Arc::from(logic);
        let strategy = DelegatingReuseStrategy {
            logic: Arc::clone(&logic),
            fallback_strategy,
        };
        Self {
            inner: AnalyzerWrapper::new(
                Box::new(DelegatingWrapperLogic(logic)),
                Box::new(strategy),
            ),
        }
    }
}

impl Analyzer for DelegatingAnalyzerWrapper {
    fn analyzer_state(&self) -> &AnalyzerState {
        self.inner.analyzer_state()
    }

    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.analysis.DelegatingAnalyzerWrapper"
    }

    fn create_components(&self, field_name: Option<&str>) -> Result<TokenStreamComponents> {
        self.inner.create_components(field_name)
    }

    fn normalize_token_stream(
        &self,
        field_name: Option<&str>,
        input: Box<dyn TokenStream>,
    ) -> Box<dyn TokenStream> {
        self.inner.normalize_token_stream(field_name, input)
    }

    fn init_reader(
        &self,
        field_name: Option<&str>,
        reader: Box<dyn CharReader>,
    ) -> Box<dyn CharReader> {
        self.inner.init_reader(field_name, reader)
    }

    fn init_reader_for_normalization(
        &self,
        field_name: Option<&str>,
        reader: Box<dyn CharReader>,
    ) -> Box<dyn CharReader> {
        self.inner.init_reader_for_normalization(field_name, reader)
    }

    fn attribute_factory(&self, field_name: Option<&str>) -> Arc<dyn AttributeFactory> {
        self.inner.attribute_factory(field_name)
    }

    fn get_position_increment_gap(&self, field_name: Option<&str>) -> i32 {
        self.inner.get_position_increment_gap(field_name)
    }

    fn get_offset_gap(&self, field_name: Option<&str>) -> i32 {
        self.inner.get_offset_gap(field_name)
    }
}

// -----------------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::any::TypeId;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::error::LuceneErrorKind;

    /// `CharTermAttribute.toString()`: the term text.
    trait TermText {
        fn term(&self) -> String;
    }

    impl<T: CharTermAttribute + ?Sized> TermText for T {
        fn term(&self) -> String {
            self.term_string()
        }
    }
    use crate::util::attribute::unwrap_all;

    /// An `AttributeHandle` is the source's own instance, as a Java field
    /// assigned from `addAttribute` is: writes through either are seen by
    /// the other, `add` again answers the same instance, `get` answers
    /// `None` for an absent interface, and a filter's source, which shares
    /// the input's maps, answers the input's instance.
    #[test]
    fn attribute_handle_is_the_sources_instance() -> Result<()> {
        let mut source = AttributeSource::new();
        let handle = AttributeHandle::<dyn CharTermAttribute>::add(&mut source)?;
        source
            .get_attribute_interface_mut::<dyn CharTermAttribute>()
            .unwrap()
            .append_string(Some("abc"));
        assert_eq!(handle.borrow().term(), "abc");
        handle.borrow_mut().set_empty();
        assert_eq!(
            source
                .get_attribute_interface::<dyn CharTermAttribute>()
                .unwrap()
                .length(),
            0
        );
        let again = AttributeHandle::<dyn CharTermAttribute>::add(&mut source)?;
        assert!(handle.same_instance(&again));
        assert!(AttributeHandle::<dyn PayloadAttribute>::get(&source).is_none());
        let filter_source = AttributeSource::new_from(&source);
        let shared = AttributeHandle::<dyn CharTermAttribute>::get(&filter_source).unwrap();
        assert!(shared.same_instance(&handle));
        Ok(())
    }

    #[derive(Debug, Default)]
    struct WhitespaceTokenizer {
        words: Vec<String>,
        index: usize,
    }

    impl TokenizerLogic for WhitespaceTokenizer {
        fn increment_token(
            &mut self,
            source: &mut AttributeSource,
            _reader: &mut dyn CharReader,
        ) -> Result<bool> {
            source.clear_attributes();
            if self.index >= self.words.len() {
                return Ok(false);
            }
            let word = &self.words[self.index];
            self.index += 1;
            source
                .get_attribute_interface_mut::<dyn CharTermAttribute>()
                .unwrap()
                .append_string(Some(word));
            Ok(true)
        }

        fn reset(
            &mut self,
            source: &mut AttributeSource,
            reader: &mut dyn CharReader,
        ) -> Result<()> {
            let mut buffer = Vec::new();
            let mut buf = [0u16; 256];
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                buffer.extend_from_slice(&buf[..n]);
            }
            self.words = String::from_utf16_lossy(&buffer)
                .split_whitespace()
                .map(|s| s.to_string())
                .collect();
            self.index = 0;
            source.clear_attributes();
            Ok(())
        }
    }

    #[derive(Debug, Default)]
    struct PassThroughFilter;

    impl TokenFilterLogic for PassThroughFilter {
        fn increment_token(
            &mut self,
            _source: &mut AttributeSource,
            input: &mut dyn TokenStream,
        ) -> Result<bool> {
            input.increment_token()
        }
    }

    #[derive(Debug, Default)]
    struct UpperCaseFilter;

    impl TokenFilterLogic for UpperCaseFilter {
        fn increment_token(
            &mut self,
            source: &mut AttributeSource,
            input: &mut dyn TokenStream,
        ) -> Result<bool> {
            if !input.increment_token()? {
                return Ok(false);
            }
            let term = source
                .get_attribute_interface_mut::<dyn CharTermAttribute>()
                .unwrap()
                .term()
                .to_uppercase();
            source
                .get_attribute_interface_mut::<dyn CharTermAttribute>()
                .unwrap()
                .set_empty();
            source
                .get_attribute_interface_mut::<dyn CharTermAttribute>()
                .unwrap()
                .append_string(Some(&term));
            Ok(true)
        }
    }

    fn term_of(stream: &dyn TokenStream) -> String {
        stream
            .attribute_source()
            .get_attribute_interface::<dyn CharTermAttribute>()
            .unwrap()
            .term()
    }

    #[test]
    fn token_stream_lifecycle() -> Result<()> {
        let mut tokenizer = Tokenizer::new(WhitespaceTokenizer::default());
        tokenizer.set_reader(Box::new(StringCharReader::new("hello world")))?;
        tokenizer.reset()?;

        assert!(tokenizer.increment_token()?);
        assert_eq!(term_of(&tokenizer), "hello");
        assert!(tokenizer.increment_token()?);
        assert_eq!(term_of(&tokenizer), "world");
        assert!(!tokenizer.increment_token()?);

        tokenizer.end()?;
        tokenizer.close()?;
        Ok(())
    }

    #[test]
    fn token_filter_unwrap_and_unwrap_all() -> Result<()> {
        let tokenizer = Box::new(Tokenizer::new(WhitespaceTokenizer::default()));
        let filter1 = TokenFilter::new(tokenizer, PassThroughFilter);
        let filter2 = TokenFilter::new(Box::new(filter1), PassThroughFilter);

        let stream: &dyn TokenStream = &filter2;
        let wrapper = stream.as_unwrappable().unwrap();
        let unwrapped_once = wrapper.unwrap();
        assert!(unwrapped_once.as_unwrappable().is_some());
        assert!(unwrapped_once
            .as_unwrappable()
            .unwrap()
            .unwrap()
            .as_unwrappable()
            .is_none());

        let base = unwrap_all(stream);
        assert!(base.as_unwrappable().is_none());
        Ok(())
    }

    #[test]
    fn token_filter_shares_attributes_with_input() -> Result<()> {
        let mut tokenizer = Tokenizer::new(WhitespaceTokenizer::default());
        tokenizer.set_reader(Box::new(StringCharReader::new("hello world")))?;

        let base = tokenizer.attribute_source() as *const AttributeSource;
        let mut filter = TokenFilter::new(Box::new(tokenizer), UpperCaseFilter);
        let wrapper = filter.attribute_source() as *const AttributeSource;

        // Different AttributeSource containers, but they share the same attribute impls.
        assert_ne!(base, wrapper);
        filter.reset()?;
        assert!(filter.increment_token()?);
        assert_eq!(term_of(&filter), "HELLO");
        filter.end()?;
        filter.close()?;
        Ok(())
    }

    #[test]
    fn char_filter_correct_offset_chains() {
        let reader = Box::new(StringCharReader::new("text"));
        let filter1: Box<dyn CharReader> = Box::new(CharFilterFn::new(reader, |off| off + 2));
        let filter2: Box<dyn CharReader> = Box::new(CharFilterFn::new(filter1, |off| off + 3));

        let chained = filter2.as_char_filter().unwrap();
        assert_eq!(chained.correct_offset(5), 10);
    }

    #[test]
    fn tokenizer_set_reader_and_reset_with_new_reader() -> Result<()> {
        let mut tokenizer = Tokenizer::new(WhitespaceTokenizer::default());

        tokenizer.set_reader(Box::new(StringCharReader::new("hello world")))?;
        tokenizer.reset()?;
        assert!(tokenizer.increment_token()?);
        assert_eq!(term_of(&tokenizer), "hello");
        assert!(tokenizer.increment_token()?);
        assert_eq!(term_of(&tokenizer), "world");
        assert!(!tokenizer.increment_token()?);
        tokenizer.end()?;
        tokenizer.close()?;

        tokenizer.set_reader(Box::new(StringCharReader::new("foo bar")))?;
        tokenizer.reset()?;
        assert!(tokenizer.increment_token()?);
        assert_eq!(term_of(&tokenizer), "foo");
        assert!(tokenizer.increment_token()?);
        assert_eq!(term_of(&tokenizer), "bar");
        assert!(!tokenizer.increment_token()?);
        tokenizer.end()?;
        tokenizer.close()?;
        Ok(())
    }

    #[test]
    fn tokenizer_set_reader_without_close_fails() {
        let mut tokenizer = Tokenizer::new(WhitespaceTokenizer::default());
        tokenizer
            .set_reader(Box::new(StringCharReader::new("a")))
            .unwrap();
        tokenizer.reset().unwrap();
        // Without close, set_reader must be rejected.
        let result = tokenizer.set_reader(Box::new(StringCharReader::new("b")));
        assert!(
            matches!(result, Err(ref __lerr) if matches!(&__lerr.kind, LuceneErrorKind::IllegalState { .. }))
        );
    }

    /// Java's `Tokenizer.reset()` cannot fail: without a reader it installs
    /// `ILLEGAL_STATE_READER`, and the first read throws its message
    /// (`Tokenizer.java:99-123`; oracle row `mis 0 nochecks.noreader` of
    /// `analysis_mocks.tsv`).
    #[test]
    fn tokenizer_reset_without_a_reader_fails_on_the_first_read() {
        let mut tokenizer = Tokenizer::new(WhitespaceTokenizer::default());
        let reset = tokenizer.reset();
        assert!(
            matches!(reset, Err(ref __lerr) if matches!(&__lerr.kind, LuceneErrorKind::IllegalState { ref message, .. } if message == ILLEGAL_STATE_READER_MESSAGE))
        );
        let mut tokenizer = Tokenizer::new(CountingLogic::default());
        tokenizer.reset().unwrap();
        match tokenizer.increment_token() {
            Err(ref __lerr) if let LuceneErrorKind::IllegalState { message, .. } = &__lerr.kind => {
                assert_eq!(message, ILLEGAL_STATE_READER_MESSAGE)
            }
            other => panic!("{other:?}"),
        }
    }

    /// A logic that reads one character per token and counts its hooks.
    #[derive(Debug, Default)]
    struct CountingLogic {
        closes: usize,
        finallys: usize,
    }

    impl TokenizerLogic for CountingLogic {
        fn increment_token(
            &mut self,
            _source: &mut AttributeSource,
            reader: &mut dyn CharReader,
        ) -> Result<bool> {
            let mut c = [0u16; 1];
            Ok(reader.read(&mut c)? == 1)
        }

        fn end(
            &mut self,
            source: &mut AttributeSource,
            _input: Option<&dyn CharReader>,
        ) -> Result<()> {
            source
                .get_attribute_interface_mut::<dyn OffsetAttribute>()
                .unwrap()
                .set_offset(3, 3);
            Ok(())
        }

        fn close(&mut self, _reader: &mut dyn CharReader) -> Result<()> {
            self.closes += 1;
            Ok(())
        }

        fn close_finally(&mut self) {
            self.finallys += 1;
        }
    }

    /// A reader whose first `failures` closes fail, counting every close.
    #[derive(Debug)]
    struct FailingClose {
        failures: usize,
        panics: bool,
        closes: Arc<AtomicUsize>,
    }

    impl CharReader for FailingClose {
        fn read(&mut self, _buf: &mut [u16]) -> Result<usize> {
            Ok(0)
        }

        fn close(&mut self) -> Result<()> {
            if self.closes.fetch_add(1, Ordering::Relaxed) < self.failures {
                assert!(!self.panics, "close panicked");
                return Err(LuceneError::illegal_state("close failed"));
            }
            Ok(())
        }
    }

    /// `Tokenizer.close()` is `input.close(); inputPending = input =
    /// ILLEGAL_STATE_READER;` (`Tokenizer.java:64-69`): a failed close leaves
    /// the input in place, so `setReader` reports the missing close and the
    /// next `close()` closes the input again. The subclass's code after
    /// `super.close()` is skipped, its `finally` block is not.
    #[test]
    fn a_failed_close_keeps_the_input_until_a_close_succeeds() {
        for panics in [false, true] {
            let closes = Arc::new(AtomicUsize::new(0));
            let mut tokenizer = Tokenizer::new(CountingLogic::default());
            tokenizer
                .set_reader(Box::new(FailingClose {
                    failures: 2,
                    panics,
                    closes: Arc::clone(&closes),
                }))
                .unwrap();
            tokenizer.reset().unwrap();

            for failed in 1..=2 {
                let closed = catch_unwind(AssertUnwindSafe(|| tokenizer.close()));
                assert_eq!(closed.is_err(), panics);
                assert!(closed.is_err() || closed.is_ok_and(|closed| closed.is_err()));
                assert_eq!(closes.load(Ordering::Relaxed), failed);
                assert_eq!(tokenizer.logic().closes, 0);
                assert_eq!(tokenizer.logic().finallys, failed);
                match tokenizer.set_reader(Box::new(StringCharReader::new("ab"))) {
                    Err(ref error)
                        if let LuceneErrorKind::IllegalState { message, .. } = &error.kind =>
                    {
                        assert_eq!(
                            message,
                            "TokenStream contract violation: close() call missing"
                        )
                    }
                    other => panic!("expected the contract violation, got {other:?}"),
                }
            }

            tokenizer.close().unwrap();
            assert_eq!(closes.load(Ordering::Relaxed), 3);
            assert_eq!(tokenizer.logic().closes, 1);
            assert_eq!(tokenizer.logic().finallys, 3);
            tokenizer
                .set_reader(Box::new(StringCharReader::new("ab")))
                .unwrap();
        }
    }

    /// JDK 25's `StringReader` checks `ensureOpen()` first in `read`,
    /// `ready` and `reset`; `markSupported` and `close` do not.
    #[test]
    fn a_closed_string_reader_answers_stream_closed() {
        fn assert_stream_closed<T: Debug>(result: Result<T>) {
            match result {
                Err(ref error) if let LuceneErrorKind::Io(io) = &error.kind => {
                    assert_eq!(
                        crate::store::java_nio_file::java_to_string(io),
                        "java.io.IOException: Stream closed"
                    )
                }
                other => panic!("expected an IOException, got {other:?}"),
            }
        }
        let mut reader = StringCharReader::new("ab");
        let mut buf = [0u16; 1];
        assert_eq!(reader.read(&mut buf).unwrap(), 1);
        reader.close().unwrap();
        assert_stream_closed(reader.read(&mut buf));
        assert_stream_closed(reader.read(&mut []));
        assert_stream_closed(reader.ready());
        assert_stream_closed(reader.reset());
        assert!(reader.mark_supported());
        reader.close().unwrap();
        assert_stream_closed(reader.read(&mut buf));
    }

    /// `Tokenizer.close()` runs whatever the reader state (Java's subclass
    /// code after `super.close()` always runs; oracle row `mis 0
    /// checks.closenoreset`), and `end()` is `endAttributes()` followed by
    /// the subclass's work, so the final offset the logic sets survives.
    #[test]
    fn tokenizer_close_and_end_reach_the_logic_in_javas_order() {
        let mut tokenizer = Tokenizer::new(CountingLogic::default());
        tokenizer.close().unwrap();
        assert_eq!(tokenizer.logic().closes, 1);
        tokenizer
            .set_reader(Box::new(StringCharReader::new("ab")))
            .unwrap();
        tokenizer.close().unwrap();
        assert_eq!(tokenizer.logic().closes, 2);

        tokenizer
            .set_reader(Box::new(StringCharReader::new("ab")))
            .unwrap();
        tokenizer.reset().unwrap();
        assert!(tokenizer.increment_token().unwrap());
        tokenizer
            .attribute_source()
            .get_attribute_interface_mut::<dyn CharTermAttribute>()
            .unwrap()
            .append_string(Some("x"));
        tokenizer.end().unwrap();
        let source = tokenizer.attribute_source();
        let offset = source
            .get_attribute_interface::<dyn OffsetAttribute>()
            .unwrap();
        assert_eq!((offset.start_offset(), offset.end_offset()), (3, 3));
        let term = source
            .get_attribute_interface::<dyn CharTermAttribute>()
            .unwrap();
        assert_eq!(term.term(), "");
        let pos_inc = source
            .get_attribute_interface::<dyn PositionIncrementAttribute>()
            .unwrap();
        assert_eq!(pos_inc.get_position_increment(), 0);
    }

    #[test]
    fn token_stream_reflect_with_includes_attributes() -> Result<()> {
        let mut tokenizer = Tokenizer::new(WhitespaceTokenizer::default());
        tokenizer.set_reader(Box::new(StringCharReader::new("lucene")))?;
        tokenizer.reset()?;
        assert!(tokenizer.increment_token()?);

        let mut entries: Vec<(String, String)> = Vec::new();
        tokenizer.reflect_with(
            &mut |_type_id: TypeId,
                  _name: &'static str,
                  key: &str,
                  value: &dyn crate::util::attribute::AttributeValue| {
                entries.push((key.to_string(), format!("{:?}", value)));
            },
        );

        assert!(entries.iter().any(|(k, _)| k == "term"));
        assert!(entries.iter().any(|(k, _)| k == "positionIncrement"));
        Ok(())
    }

    #[test]
    fn default_factory_creates_packed_token_attribute() {
        let factory = default_token_attribute_factory();
        let mut source = AttributeSource::new_with_factory(factory);
        source
            .add_attribute_interface::<dyn CharTermAttribute>()
            .unwrap();

        assert!(source.has_attribute::<PackedTokenAttributeImpl>());
        assert!(source.has_attribute_by_id(TypeId::of::<dyn OffsetAttribute>()));
        assert!(source.has_attribute_by_id(TypeId::of::<dyn PositionIncrementAttribute>()));
        assert!(source.has_attribute_by_id(TypeId::of::<dyn PositionLengthAttribute>()));
        assert!(source.has_attribute_by_id(TypeId::of::<dyn TypeAttribute>()));

        let impl_count = source.attribute_impls_iter().count();
        assert_eq!(impl_count, 1);
    }

    // -------------------------------------------------------------------------
    // CharacterUtils and ReusableStringReader
    // -------------------------------------------------------------------------

    #[test]
    fn character_utils_to_lower_case_ascii_and_unicode() {
        let mut buf: Vec<u16> = "HELLO Ω É".encode_utf16().collect();
        let len = buf.len();
        to_lower_case(&mut buf, 0, len);
        assert_eq!(String::from_utf16_lossy(&buf), "hello ω é");
    }

    #[test]
    fn character_utils_to_lower_case_preserves_tail() {
        let mut buf: Vec<u16> = "AbCdefG".encode_utf16().collect();
        to_lower_case(&mut buf, 1, 4);
        assert_eq!(String::from_utf16_lossy(&buf), "AbcdefG");
    }

    #[test]
    fn reusable_string_reader_reset_with_new_value() {
        let mut reader = ReusableStringReader::new();
        reader.set_value("hello world");

        let mut buf = [0u16; 5];
        assert_eq!(reader.read(&mut buf).unwrap(), 5);
        assert_eq!(String::from_utf16_lossy(&buf), "hello");

        reader.set_value("foo");
        assert_eq!(reader.read(&mut buf).unwrap(), 3);
        assert_eq!(String::from_utf16_lossy(&buf[..3]), "foo");
    }

    // -------------------------------------------------------------------------
    // LowerCaseFilter
    // -------------------------------------------------------------------------

    #[test]
    fn lower_case_filter_ascii_and_unicode() -> Result<()> {
        let mut tokenizer = Tokenizer::new(WhitespaceTokenizer::default());
        tokenizer.set_reader(Box::new(StringCharReader::new("HELLO Ω É ß")))?;
        let mut filter = new_lower_case_filter(Box::new(tokenizer)).unwrap();
        filter.reset()?;

        assert!(filter.increment_token()?);
        assert_eq!(term_of(&filter), "hello");
        assert!(filter.increment_token()?);
        assert_eq!(term_of(&filter), "ω");
        assert!(filter.increment_token()?);
        assert_eq!(term_of(&filter), "é");
        assert!(filter.increment_token()?);
        assert_eq!(term_of(&filter), "ß");
        assert!(!filter.increment_token()?);

        filter.end()?;
        filter.close()?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // FilteringTokenFilter
    // -------------------------------------------------------------------------

    #[derive(Debug)]
    struct RejectShortLogic {
        min_len: usize,
    }

    impl FilteringTokenFilterLogic for RejectShortLogic {
        fn accept(&mut self, source: &AttributeSource) -> Result<bool> {
            let len = source
                .get_attribute_interface::<dyn CharTermAttribute>()
                .unwrap()
                .length();
            Ok(len >= self.min_len)
        }
    }

    #[test]
    fn filtering_token_filter_skips_rejected_tokens_and_adjusts_positions() -> Result<()> {
        let mut tokenizer = Tokenizer::new(WhitespaceTokenizer::default());
        tokenizer.set_reader(Box::new(StringCharReader::new("a big cat")))?;
        let mut filter =
            new_filtering_token_filter(Box::new(tokenizer), RejectShortLogic { min_len: 3 })
                .unwrap();
        filter.reset()?;

        // 'a' is rejected, 'big' is accepted with position increment 2.
        assert!(filter.increment_token()?);
        assert_eq!(term_of(&filter), "big");
        assert_eq!(
            filter
                .attribute_source()
                .get_attribute_interface::<dyn PositionIncrementAttribute>()
                .unwrap()
                .get_position_increment(),
            2
        );

        assert!(filter.increment_token()?);
        assert_eq!(term_of(&filter), "cat");
        assert_eq!(
            filter
                .attribute_source()
                .get_attribute_interface::<dyn PositionIncrementAttribute>()
                .unwrap()
                .get_position_increment(),
            1
        );

        assert!(!filter.increment_token()?);
        filter.end()?;
        assert_eq!(
            filter
                .attribute_source()
                .get_attribute_interface::<dyn PositionIncrementAttribute>()
                .unwrap()
                .get_position_increment(),
            0
        );
        filter.close()?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // StopFilter
    // -------------------------------------------------------------------------

    #[test]
    fn stop_filter_removes_configured_words() -> Result<()> {
        let stop_words = make_stop_set(["is", "a", "the"], false);
        let mut tokenizer = Tokenizer::new(WhitespaceTokenizer::default());
        tokenizer.set_reader(Box::new(StringCharReader::new("the quick is a fox")))?;
        let mut filter = new_stop_filter(Box::new(tokenizer), stop_words).unwrap();
        filter.reset()?;

        assert!(filter.increment_token()?);
        assert_eq!(term_of(&filter), "quick");
        assert!(filter.increment_token()?);
        assert_eq!(term_of(&filter), "fox");
        assert!(!filter.increment_token()?);

        filter.end()?;
        filter.close()?;
        Ok(())
    }

    #[test]
    fn stop_filter_case_insensitive_stop_set() -> Result<()> {
        let stop_words = make_stop_set(["The"], true);
        let mut tokenizer = Tokenizer::new(WhitespaceTokenizer::default());
        tokenizer.set_reader(Box::new(StringCharReader::new("the cat")))?;
        let mut filter = new_stop_filter(Box::new(tokenizer), stop_words).unwrap();
        filter.reset()?;

        assert!(filter.increment_token()?);
        assert_eq!(term_of(&filter), "cat");
        assert!(!filter.increment_token()?);

        filter.end()?;
        filter.close()?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // WordlistLoader
    // -------------------------------------------------------------------------

    #[test]
    fn wordlist_loader_get_word_set_parses_lines() {
        let text = "  hello  \n\nworld\n  \n";
        let set = get_word_set(text.lines());
        assert_eq!(set.size(), 2);
        assert!(set.contains(Some("hello")));
        assert!(set.contains(Some("world")));
    }

    #[test]
    fn wordlist_loader_get_word_set_ignoring_comments() {
        let text = "alpha\n# comment\nbeta\n# another\ngamma";
        let set = get_word_set_ignoring_comments(text.lines(), "#");
        assert_eq!(set.size(), 3);
        assert!(set.contains(Some("alpha")));
        assert!(set.contains(Some("beta")));
        assert!(set.contains(Some("gamma")));
    }

    #[test]
    fn wordlist_loader_get_snowball_word_set_parses_snowball_format() {
        let text = "a an the | English articles\nis are was were | verbs";
        let set = get_snowball_word_set(text.lines());
        assert_eq!(set.size(), 7);
        for word in ["a", "an", "the", "is", "are", "was", "were"] {
            assert!(set.contains(Some(word)));
        }
    }

    // -------------------------------------------------------------------------
    // Analyzer
    // -------------------------------------------------------------------------

    #[derive(Debug)]
    struct WhitespaceAnalyzer {
        state: AnalyzerState,
    }

    impl WhitespaceAnalyzer {
        fn new() -> Self {
            Self {
                state: AnalyzerState::new(Box::new(GlobalReuseStrategy)),
            }
        }
    }

    impl Analyzer for WhitespaceAnalyzer {
        fn analyzer_state(&self) -> &AnalyzerState {
            &self.state
        }

        fn java_class_name(&self) -> &'static str {
            "org.apache.lucene.analysis.core.WhitespaceAnalyzer"
        }

        fn create_components(&self, _field_name: Option<&str>) -> Result<TokenStreamComponents> {
            let tokenizer = Arc::new(AtomicRefCell::new(Tokenizer::new(
                WhitespaceTokenizer::default(),
            )));
            Ok(TokenStreamComponents::from_tokenizer(tokenizer))
        }
    }

    fn collect_terms(stream: Arc<AtomicRefCell<dyn TokenStream>>) -> Result<Vec<String>> {
        let mut terms = Vec::new();
        let mut stream = stream.borrow_mut();
        stream.reset()?;
        while stream.increment_token()? {
            let term = stream
                .attribute_source()
                .get_attribute_interface::<dyn CharTermAttribute>()
                .unwrap()
                .term();
            terms.push(term);
        }
        stream.end()?;
        stream.close()?;
        Ok(terms)
    }

    /// Drains a boxed stream, as [`collect_terms`] drains a shared one.
    fn collect_boxed_terms(stream: &mut dyn TokenStream) -> Result<Vec<String>> {
        let mut terms = Vec::new();
        stream.reset()?;
        while stream.increment_token()? {
            let term = stream
                .attribute_source()
                .get_attribute_interface::<dyn CharTermAttribute>()
                .unwrap()
                .term();
            terms.push(term);
        }
        stream.end()?;
        stream.close()?;
        Ok(terms)
    }

    /// The address of a boxed stream, for identity checks.
    fn stream_address(stream: &dyn TokenStream) -> *const () {
        (stream as *const dyn TokenStream).cast::<()>()
    }

    /// `SharedTokenStream::reuse_or_new` hands back the wrapper `reuse`
    /// holds when it wraps the same stream, as Java's `Field.tokenStream`
    /// hands back the analyzer's one stream object: the reused wrapper reads
    /// the next value, sees an attribute the chain added since it was built,
    /// and has its view rebuilt when the chain's attributes were removed. A
    /// wrapper of another stream stays in `reuse` and a new one is returned.
    #[test]
    fn shared_token_stream_reuses_the_wrapper_of_the_same_stream() -> Result<()> {
        let analyzer = WhitespaceAnalyzer::new();
        let mut reuse: Option<Box<dyn TokenStream>> = None;
        let stream = analyzer.token_stream_from_str("field", "hello world")?;
        let mut wrapper = SharedTokenStream::reuse_or_new(stream, &mut reuse);
        assert_eq!(
            collect_boxed_terms(wrapper.as_mut())?,
            vec!["hello", "world"]
        );
        assert!(wrapper
            .attribute_source()
            .get_attribute_interface::<dyn PayloadAttribute>()
            .is_none());
        let address = stream_address(wrapper.as_ref());
        reuse = Some(wrapper);

        // The same components' stream, with an attribute added since.
        let stream = analyzer.token_stream_from_str("field", "second value")?;
        stream
            .borrow_mut()
            .attribute_source_mut()
            .add_attribute_interface::<dyn PayloadAttribute>()?;
        let mut wrapper = SharedTokenStream::reuse_or_new(Arc::clone(&stream), &mut reuse);
        assert!(reuse.is_none(), "the wrapper is taken out of the slot");
        assert_eq!(stream_address(wrapper.as_ref()), address);
        assert!(wrapper
            .attribute_source()
            .get_attribute_interface::<dyn PayloadAttribute>()
            .is_some());
        assert_eq!(
            collect_boxed_terms(wrapper.as_mut())?,
            vec!["second", "value"]
        );
        reuse = Some(wrapper);

        // The chain's attributes removed: the reused wrapper's view is rebuilt
        // and no longer lends the removed attribute.
        stream
            .borrow_mut()
            .attribute_source_mut()
            .remove_all_attributes();
        let wrapper = SharedTokenStream::reuse_or_new(Arc::clone(&stream), &mut reuse);
        assert_eq!(stream_address(wrapper.as_ref()), address);
        assert!(wrapper
            .attribute_source()
            .get_attribute_interface::<dyn PayloadAttribute>()
            .is_none());
        assert!(wrapper
            .attribute_source()
            .get_attribute_interface::<dyn CharTermAttribute>()
            .is_none());
        reuse = Some(wrapper);

        // Another stream: a new wrapper, and the held one stays in the slot.
        let other = WhitespaceAnalyzer::new().token_stream_from_str("field", "other")?;
        let mut wrapper = SharedTokenStream::reuse_or_new(other, &mut reuse);
        assert!(reuse
            .as_deref()
            .is_some_and(|held| stream_address(held) == address));
        assert_ne!(stream_address(wrapper.as_ref()), address);
        assert_eq!(collect_boxed_terms(wrapper.as_mut())?, vec!["other"]);
        Ok(())
    }

    #[test]
    fn analyzer_tokenizes_string_and_closes() -> Result<()> {
        let analyzer = WhitespaceAnalyzer::new();
        let stream = analyzer.token_stream_from_str("field", "hello world")?;
        assert_eq!(collect_terms(stream)?, vec!["hello", "world"]);
        analyzer.close();
        assert!(analyzer.analyzer_state().is_closed());
        Ok(())
    }

    #[test]
    fn analyzer_normalizes_to_single_token() -> Result<()> {
        let analyzer = WhitespaceAnalyzer::new();
        let term = analyzer.normalize("field", "Hello")?;
        assert_eq!(term.utf8_to_string()?, "Hello");
        Ok(())
    }

    /// G-110: `Analyzer.normalize` wraps an `IOException` from the char
    /// filters in `IllegalStateException("Normalization threw an unexpected
    /// exception", e)` (`Analyzer.java:229-231, 261-263`); a non-I/O failure passes
    /// through.
    #[test]
    fn gap_g110_normalize_wraps_io_exceptions() {
        #[derive(Debug)]
        struct FailingReader(bool);
        impl CharReader for FailingReader {
            fn read(&mut self, _buf: &mut [u16]) -> Result<usize> {
                if self.0 {
                    Err(LuceneError::from(LuceneErrorKind::Io(
                        std::io::Error::other("boom"),
                    )))
                } else {
                    Err(LuceneError::illegal_argument("not I/O".to_string()))
                }
            }
            fn close(&mut self) -> Result<()> {
                Ok(())
            }
        }
        #[derive(Debug)]
        struct FailingNormalization {
            inner: WhitespaceAnalyzer,
            io: bool,
        }
        impl Analyzer for FailingNormalization {
            fn analyzer_state(&self) -> &AnalyzerState {
                self.inner.analyzer_state()
            }
            fn java_class_name(&self) -> &'static str {
                "org.apache.lucene.analysis.core.WhitespaceAnalyzer"
            }
            fn create_components(&self, field_name: Option<&str>) -> Result<TokenStreamComponents> {
                self.inner.create_components(field_name)
            }
            fn init_reader_for_normalization(
                &self,
                _field_name: Option<&str>,
                _reader: Box<dyn CharReader>,
            ) -> Box<dyn CharReader> {
                Box::new(FailingReader(self.io))
            }
        }
        let analyzer = FailingNormalization {
            inner: WhitespaceAnalyzer::new(),
            io: true,
        };
        let error = analyzer.normalize("f", "x").unwrap_err();
        match &error.kind {
            LuceneErrorKind::IllegalState { message, cause, .. } => {
                assert_eq!(message, "Normalization threw an unexpected exception");
                assert!(cause.as_ref().is_some_and(|c| c.is_io_exception()));
            }
            other => panic!("expected IllegalStateException, got {other:?}"),
        }
        let analyzer = FailingNormalization {
            inner: WhitespaceAnalyzer::new(),
            io: false,
        };
        assert!(analyzer
            .normalize("f", "x")
            .unwrap_err()
            .is_illegal_argument_exception());
    }

    /// G-110: `QueryBuilder.createFieldQuery(Analyzer, ...)` wraps an
    /// `IOException` of the analysis chain in `RuntimeException("Error
    /// analyzing query text", e)` (`QueryBuilder.java:255-259`).
    #[test]
    fn gap_g110_query_builder_wraps_analysis_io_exceptions() {
        use crate::util::query_builder::{QueryBuilder, QueryBuilderOps};
        #[derive(Debug)]
        struct FailingReader;
        impl CharReader for FailingReader {
            fn read(&mut self, _buf: &mut [u16]) -> Result<usize> {
                Err(LuceneError::from(LuceneErrorKind::Io(
                    std::io::Error::other("boom"),
                )))
            }
            fn close(&mut self) -> Result<()> {
                Ok(())
            }
        }
        #[derive(Debug)]
        struct FailingAnalyzer(WhitespaceAnalyzer);
        impl Analyzer for FailingAnalyzer {
            fn analyzer_state(&self) -> &AnalyzerState {
                self.0.analyzer_state()
            }
            fn java_class_name(&self) -> &'static str {
                "org.apache.lucene.analysis.core.WhitespaceAnalyzer"
            }
            fn create_components(&self, field_name: Option<&str>) -> Result<TokenStreamComponents> {
                self.0.create_components(field_name)
            }
            fn init_reader(
                &self,
                _field_name: Option<&str>,
                _reader: Box<dyn CharReader>,
            ) -> Box<dyn CharReader> {
                Box::new(FailingReader)
            }
        }
        let builder = QueryBuilder::new(Some(Arc::new(FailingAnalyzer(WhitespaceAnalyzer::new()))));
        let error = builder
            .create_boolean_query(Some("f"), "a b")
            .expect_err("the analysis fails");
        match &error.kind {
            LuceneErrorKind::Unchecked {
                class,
                message,
                cause,
            } => {
                assert_eq!(*class, "java.lang.RuntimeException");
                assert_eq!(message.as_deref(), Some("Error analyzing query text"));
                assert!(cause.as_ref().is_some_and(|c| c.is_io_exception()));
            }
            other => panic!("expected RuntimeException, got {other:?}"),
        }
    }

    /// G-006: `DelegatingAnalyzerWrapper` installs a `DelegatingReuseStrategy`
    /// (`DelegatingAnalyzerWrapper.java:45-102`) that keeps the wrapper's
    /// components in the *wrapped* analyzer's reuse strategy. With a wrapped
    /// analyzer on `GLOBAL_REUSE_STRATEGY`, two fields delegating to it share
    /// one set of components even though the fallback strategy is per field.
    #[test]
    fn gap_g006_delegating_wrapper_reuses_through_the_wrapped_strategy() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        #[derive(Debug)]
        struct Counting {
            inner: WhitespaceAnalyzer,
            created: AtomicUsize,
        }
        impl Analyzer for Counting {
            fn analyzer_state(&self) -> &AnalyzerState {
                self.inner.analyzer_state()
            }
            fn java_class_name(&self) -> &'static str {
                "org.apache.lucene.analysis.core.WhitespaceAnalyzer"
            }
            fn create_components(&self, field_name: Option<&str>) -> Result<TokenStreamComponents> {
                self.created.fetch_add(1, Ordering::SeqCst);
                self.inner.create_components(field_name)
            }
        }
        #[derive(Debug)]
        struct Logic(Arc<Counting>);
        impl DelegatingAnalyzerWrapperLogic for Logic {
            fn get_wrapped_analyzer(&self, _field_name: Option<&str>) -> &dyn Analyzer {
                &*self.0
            }
        }
        let wrapped = Arc::new(Counting {
            inner: WhitespaceAnalyzer::new(),
            created: AtomicUsize::new(0),
        });
        let wrapper = DelegatingAnalyzerWrapper::new(
            Box::new(PerFieldReuseStrategy),
            Box::new(Logic(Arc::clone(&wrapped))),
        );
        let first = wrapper.token_stream_from_str("a", "x y")?;
        assert_eq!(collect_terms(Arc::clone(&first))?, vec!["x", "y"]);
        let second = wrapper.token_stream_from_str("b", "z")?;
        assert_eq!(collect_terms(Arc::clone(&second))?, vec!["z"]);
        assert_eq!(wrapped.created.load(Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(&first, &second));
        Ok(())
    }

    /// `tokenStream(String, String)` reuses the components' string reader,
    /// as `Analyzer.java:184-198` does, and each call reads its own text.
    #[test]
    fn token_stream_from_str_reuses_the_string_reader() -> Result<()> {
        let analyzer = WhitespaceAnalyzer::new();
        let reader_of = |analyzer: &WhitespaceAnalyzer| {
            analyzer
                .analyzer_state()
                .reuse_strategy()
                .get_reusable_components(analyzer.analyzer_state(), Some("field"))
                .expect("components are stored")
                .borrow()
                .reusable_string_reader
                .clone()
                .expect("the string reader is kept")
        };
        let stream = analyzer.token_stream_from_str("field", "hello big world")?;
        assert_eq!(collect_terms(stream)?, vec!["hello", "big", "world"]);
        let first = reader_of(&analyzer);
        let stream = analyzer.token_stream_from_str("field", "x")?;
        assert_eq!(collect_terms(stream)?, vec!["x"]);
        assert!(Arc::ptr_eq(&first, &reader_of(&analyzer)));
        Ok(())
    }

    #[test]
    fn global_reuse_strategy_reuses_components() -> Result<()> {
        let analyzer = WhitespaceAnalyzer::new();
        let _stream1 = analyzer.token_stream_from_str("field", "hello")?;
        let components1 = analyzer
            .analyzer_state()
            .reuse_strategy()
            .get_reusable_components(analyzer.analyzer_state(), Some("field"));
        let _stream2 = analyzer.token_stream_from_str("field", "world")?;
        let components2 = analyzer
            .analyzer_state()
            .reuse_strategy()
            .get_reusable_components(analyzer.analyzer_state(), Some("field"));
        assert!(components1.is_some());
        assert!(components2.is_some());
        assert!(Arc::ptr_eq(
            components1.as_ref().unwrap(),
            components2.as_ref().unwrap()
        ));
        Ok(())
    }

    #[derive(Debug)]
    struct PerFieldAnalyzer {
        state: AnalyzerState,
    }

    impl PerFieldAnalyzer {
        fn new() -> Self {
            Self {
                state: AnalyzerState::new(Box::new(PerFieldReuseStrategy)),
            }
        }
    }

    impl Analyzer for PerFieldAnalyzer {
        fn analyzer_state(&self) -> &AnalyzerState {
            &self.state
        }

        fn java_class_name(&self) -> &'static str {
            "org.apache.lucene.analysis.miscellaneous.PerFieldAnalyzerWrapper"
        }

        fn create_components(&self, _field_name: Option<&str>) -> Result<TokenStreamComponents> {
            let tokenizer = Arc::new(AtomicRefCell::new(Tokenizer::new(
                WhitespaceTokenizer::default(),
            )));
            Ok(TokenStreamComponents::from_tokenizer(tokenizer))
        }
    }

    #[test]
    fn per_field_reuse_strategy_reuses_components_per_field() -> Result<()> {
        let analyzer = PerFieldAnalyzer::new();
        let _stream1 = analyzer.token_stream_from_str("title", "hello")?;
        let _stream2 = analyzer.token_stream_from_str("body", "world")?;
        let title_components = analyzer
            .analyzer_state()
            .reuse_strategy()
            .get_reusable_components(analyzer.analyzer_state(), Some("title"));
        let body_components = analyzer
            .analyzer_state()
            .reuse_strategy()
            .get_reusable_components(analyzer.analyzer_state(), Some("body"));
        assert!(title_components.is_some());
        assert!(body_components.is_some());
        assert!(!Arc::ptr_eq(
            title_components.as_ref().unwrap(),
            body_components.as_ref().unwrap()
        ));
        Ok(())
    }

    #[test]
    fn analyzer_wrapper_delegates_and_can_wrap_components() -> Result<()> {
        #[derive(Debug)]
        struct UpperCaseWrappingLogic {
            delegate: WhitespaceAnalyzer,
        }

        impl AnalyzerWrapperLogic for UpperCaseWrappingLogic {
            fn get_wrapped_analyzer(&self, _field_name: Option<&str>) -> &dyn Analyzer {
                &self.delegate
            }

            fn wrap_components(
                &self,
                _field_name: Option<&str>,
                components: TokenStreamComponents,
            ) -> TokenStreamComponents {
                let sink = components.token_stream();
                let shared = SharedTokenStream::new(sink);
                let filter = TokenFilter::new(Box::new(shared), UpperCaseFilter);
                let new_sink: Arc<AtomicRefCell<dyn TokenStream>> =
                    Arc::new(AtomicRefCell::new(filter));
                components.with_sink(new_sink)
            }
        }

        let delegate = WhitespaceAnalyzer::new();
        let wrapper = AnalyzerWrapper::new(
            Box::new(UpperCaseWrappingLogic { delegate }),
            Box::new(GlobalReuseStrategy),
        );
        let stream = wrapper.token_stream_from_str("field", "hello world")?;
        assert_eq!(collect_terms(stream)?, vec!["HELLO", "WORLD"]);
        Ok(())
    }

    #[test]
    fn delegating_analyzer_wrapper_delegates_per_field() -> Result<()> {
        #[derive(Debug)]
        struct PerFieldLogic {
            title: WhitespaceAnalyzer,
            body: WhitespaceAnalyzer,
        }

        impl DelegatingAnalyzerWrapperLogic for PerFieldLogic {
            fn get_wrapped_analyzer(&self, field_name: Option<&str>) -> &dyn Analyzer {
                match field_name {
                    Some("title") => &self.title,
                    _ => &self.body,
                }
            }
        }

        let logic = PerFieldLogic {
            title: WhitespaceAnalyzer::new(),
            body: WhitespaceAnalyzer::new(),
        };
        let wrapper =
            DelegatingAnalyzerWrapper::new(Box::new(GlobalReuseStrategy), Box::new(logic));
        let title_stream = wrapper.token_stream_from_str("title", "hello world")?;
        let body_stream = wrapper.token_stream_from_str("body", "foo bar")?;
        assert_eq!(collect_terms(title_stream)?, vec!["hello", "world"]);
        assert_eq!(collect_terms(body_stream)?, vec!["foo", "bar"]);
        Ok(())
    }
}

#[cfg(test)]
mod reader_default_tests {
    use super::{CharReader, Result};

    /// A reader that overrides neither method: `java.io.Reader`'s defaults.
    #[derive(Debug)]
    struct Plain;

    impl CharReader for Plain {
        fn read(&mut self, _buf: &mut [u16]) -> Result<usize> {
            Ok(0)
        }
        fn close(&mut self) -> Result<()> {
            Ok(())
        }
    }

    /// JDK 25 `Reader.markSupported()` and `Reader.ready()` both answer
    /// `false` (verified on JDK 25.0.5 with an anonymous `Reader` subclass).
    #[test]
    fn mark_supported_and_ready_default_to_false() {
        let mut r = Plain;
        assert!(!r.mark_supported());
        assert!(!r.ready().unwrap());
        let mut boxed: Box<dyn CharReader> = Box::new(Plain);
        assert!(!boxed.mark_supported());
        assert!(!boxed.ready().unwrap());
    }

    /// JDK 25 `StringReader` (probe on 25.0.5): `markSupported()` is `true`,
    /// open or closed; `ready()` is `true` while open, even empty or at its
    /// end, and throws `IOException("Stream closed")` once closed.
    #[test]
    fn string_reader_overrides_match_jdk25() {
        use super::StringCharReader;
        use crate::error::LuceneErrorKind;

        let mut r = StringCharReader::new("ab");
        assert!(r.mark_supported());
        assert!(r.ready().unwrap());
        let mut buf = [0u16; 2];
        assert_eq!(r.read(&mut buf).unwrap(), 2);
        assert!(r.ready().unwrap());
        assert!(StringCharReader::new("").ready().unwrap());
        r.close().unwrap();
        assert!(r.mark_supported());
        match r.ready().unwrap_err().into_kind() {
            LuceneErrorKind::Io(e) => assert_eq!(
                crate::store::java_nio_file::java_to_string(&e),
                "java.io.IOException: Stream closed"
            ),
            other => panic!("expected an IOException, got {other:?}"),
        }
    }
}
