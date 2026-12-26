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

//! Tokenizer that uses a `BreakIterator` to tokenize Thai text, ported from
//! `org.apache.lucene.analysis.th.ThaiTokenizer`.

use std::sync::{Arc, LazyLock};

use rucene::analysis::{
    default_token_attribute_factory, CharArraySet, CharReader, CharTermAttribute, OffsetAttribute,
    Tokenizer,
};
use rucene::error::{LuceneError, Result};
use rucene::util::attribute::{AttributeFactory, AttributeSource};

use crate::analysis::util::char_array_iterator::CharArrayIterator;
use crate::analysis::util::segmenting_tokenizer_base::{
    check_buffer_size, segmenting_tokenizer_base_source, SegmentingTokenizerBase,
    SegmentingTokenizerBaseAdapter, SegmentingTokenizerBaseLogic, BUFFERMAX,
};
use crate::jdk::break_iterator::{get_sentence_instance, get_word_instance, BreakIterator, DONE};
use crate::jdk::character::{code_point_at, is_digit, is_letter, is_whitespace};
use crate::jdk::locale::Locale;

/// The static state of `ThaiTokenizer`: `proto`, the Thai word instance,
/// and `DBBI_AVAILABLE`, which the static initializer computes with it.
struct Prototype {
    proto: Box<dyn BreakIterator>,
    dbbi_available: bool,
}

/// `proto` and the static initializer that checks it.
static PROTO: LazyLock<Prototype> = LazyLock::new(|| {
    let locale = Locale::builder_from_language_tag("th")
        .expect("INVARIANT: `th` is a well-formed language tag");
    let mut proto = get_word_instance(&locale);
    // check that we have a working dictionary-based break iterator for thai
    proto.set_text_str("ภาษาไทย");
    let dbbi_available = proto
        .is_boundary(4)
        .expect("INVARIANT: 4 is inside the seven-unit text");
    Prototype {
        proto,
        dbbi_available,
    }
});

/// True if the JRE supports a working dictionary-based breakiterator for
/// Thai. If this is false, this tokenizer will not work at all!
///
/// Equivalent to `ThaiTokenizer.DBBI_AVAILABLE`: the Thai word instance of
/// the `BreakIterator` emulation ([`crate::jdk::break_iterator`]), set to
/// `"ภาษาไทย"`, answers whether 4 is a boundary.
pub static DBBI_AVAILABLE: LazyLock<bool> = LazyLock::new(|| PROTO.dbbi_available);

/// used for breaking the text into sentences: `ThaiTokenizer.sentenceProto`,
/// `BreakIterator.getSentenceInstance(Locale.ROOT)`.
static SENTENCE_PROTO: LazyLock<Box<dyn BreakIterator>> =
    LazyLock::new(|| get_sentence_instance(&Locale::default()));

/// Default buffer size in UTF-16 units for Thai sentence segmentation.
///
/// Equivalent to `ThaiTokenizer.DEFAULT_BUFFER_SIZE`, `BUFFERMAX`.
pub const DEFAULT_BUFFER_SIZE: i32 = BUFFERMAX as i32;

/// The body of [`ThaiTokenizer`]: what Lucene's `ThaiTokenizer` adds to
/// `SegmentingTokenizerBase`.
#[derive(Debug)]
pub struct ThaiTokenizerLogic {
    word_breaker: Box<dyn BreakIterator>,
    wrapper: CharArrayIterator,
    /// `userDictionary`, `None` for Java's `null`.
    user_dictionary: Option<Arc<CharArraySet>>,
    /// The length of the shortest dictionary word that is not empty.
    min_dict_word_len: i32,
    max_dict_word_len: i32,
    /// The package-private `sentenceStart`.
    pub(crate) sentence_start: i32,
    /// The package-private `sentenceEnd`.
    pub(crate) sentence_end: i32,
}

impl ThaiTokenizerLogic {
    /// Points the wrapper and the word breaker at the sentence of `buffer`,
    /// whose reference they keep.
    fn set_sentence_text(&mut self, buffer: Arc<[u16]>) {
        self.wrapper.set_shared_text(
            buffer,
            self.sentence_start,
            self.sentence_end - self.sentence_start,
        );
        self.word_breaker.set_text(Box::new(self.wrapper.clone()));
    }

    /// The end of the longest dictionary word that begins at `start` in the
    /// sentence, both relative to its start, or `None`.
    fn dictionary_end(&self, buffer: &[u16], start: i32) -> Option<i32> {
        let dictionary = self.user_dictionary.as_deref().filter(|d| !d.is_empty())?;
        let from = self.sentence_start + start;
        let max_len = self.max_dict_word_len.min(self.sentence_end - from);
        debug_assert!(self.min_dict_word_len > 0);
        (self.min_dict_word_len..=max_len)
            .rev()
            .find(|&l| dictionary.contains_chars(Some(buffer), from as usize, l as usize))
            .map(|l| start + l)
    }
}

impl SegmentingTokenizerBaseLogic for ThaiTokenizerLogic {
    /// Equivalent to `ThaiTokenizer.isSafeEnd(char)`: the inherited break
    /// positions, or any whitespace.
    fn is_safe_end(&self, ch: u16) -> bool {
        matches!(ch, 0x000D | 0x000A | 0x0085 | 0x2028 | 0x2029) || is_whitespace(i32::from(ch))
    }

    /// Equivalent to `ThaiTokenizer.setNextSentence(int, int)`.
    fn set_next_sentence(&mut self, buffer: &Arc<[u16]>, sentence_start: i32, sentence_end: i32) {
        self.sentence_start = sentence_start;
        self.sentence_end = sentence_end;
        self.set_sentence_text(Arc::clone(buffer));
    }

    /// Equivalent to `ThaiTokenizer.incrementWord()`.
    fn increment_word(
        &mut self,
        source: &mut AttributeSource,
        buffer: &[u16],
        offset: i32,
        input: &dyn CharReader,
    ) -> bool {
        let mut start = self.word_breaker.current();
        if start == DONE {
            return false; // BreakIterator exhausted
        }

        // find the next set of boundaries, skipping over non-tokens
        let mut end = self.word_breaker.next();
        while end != DONE && {
            let cp = code_point_at(
                buffer,
                (self.sentence_start + start) as usize,
                self.sentence_end as usize,
            );
            !(is_letter(cp) || is_digit(cp))
        } {
            start = end;
            end = self.word_breaker.next();
        }

        if end == DONE {
            return false; // BreakIterator exhausted
        }

        let mut reanchor = false;
        if let Some(custom_end) = self.dictionary_end(buffer, start) {
            if custom_end != end {
                end = custom_end;
                if end >= self.sentence_end - self.sentence_start {
                    self.word_breaker.last();
                } else if self
                    .word_breaker
                    .is_boundary(end)
                    .expect("INVARIANT: `end` is inside the sentence")
                {
                    self.word_breaker
                        .following(end - 1)
                        .expect("INVARIANT: `end - 1` is inside the sentence");
                } else {
                    reanchor = true;
                }
            }
        }

        source.clear_attributes();
        let from = (self.sentence_start + start) as usize;
        let chars: &[u16] = &buffer[from..from + (end - start) as usize];
        source
            .get_attribute_interface_mut::<dyn CharTermAttribute>()
            .expect("INVARIANT: the constructor added the CharTermAttribute")
            .copy_buffer(chars, 0, chars.len());
        let start_offset = Tokenizer::<SegmentingTokenizerBaseAdapter<Self>>::correct_offset_of(
            Some(input),
            offset + self.sentence_start + start,
        );
        let end_offset = Tokenizer::<SegmentingTokenizerBaseAdapter<Self>>::correct_offset_of(
            Some(input),
            offset + self.sentence_start + end,
        );
        source
            .get_attribute_interface_mut::<dyn OffsetAttribute>()
            .expect("INVARIANT: the constructor added the OffsetAttribute")
            .set_offset(start_offset, end_offset);

        if reanchor {
            self.sentence_start += end;
            // the wrapper already references `buffer`: only its region moves
            let buffer = Arc::clone(self.wrapper.get_text());
            self.set_sentence_text(buffer);
        }

        true
    }
}

/// Tokenizer that use `BreakIterator` to tokenize Thai text.
///
/// Supports an optional user dictionary (a [`CharArraySet`]) for custom or
/// domain-specific words. When a user dictionary word matches, it takes
/// precedence over default segmentation boundaries.
///
/// WARNING: this tokenizer may not be supported by all JREs. It is known to
/// work with Sun/Oracle and Harmony JREs. If your application needs to be
/// fully portable, consider using ICUTokenizer instead, which uses an ICU
/// Thai `BreakIterator` that will always be available.
///
/// Equivalent to `org.apache.lucene.analysis.th.ThaiTokenizer`, which
/// extends `SegmentingTokenizerBase`: a [`SegmentingTokenizerBase`] over
/// [`ThaiTokenizerLogic`]. Its word breaks come from the Thai word instance
/// of the `BreakIterator` emulation, whose dictionary is the installed JDK's
/// `thai_dict`, or ICU's word list without one (see
/// [`crate::jdk::break_dictionary`]).
pub type ThaiTokenizer = SegmentingTokenizerBase<ThaiTokenizerLogic>;

/// The source and body of a `ThaiTokenizer` over `factory`: the
/// `SegmentingTokenizerBase` fields, then `ThaiTokenizer`'s.
///
/// # Errors
///
/// `IllegalArgumentException("bufferSize must be > 0")` for a `buffer_size`
/// below 1, before
/// `UnsupportedOperationException("This JRE does not have support for Thai
/// segmentation")` when [`DBBI_AVAILABLE`] is false, and what `factory`
/// raises for an attribute it cannot implement.
pub(crate) fn thai_tokenizer_parts(
    factory: Arc<dyn AttributeFactory>,
    user_dictionary: Option<Arc<CharArraySet>>,
    buffer_size: i32,
) -> Result<(
    AttributeSource,
    SegmentingTokenizerBaseAdapter<ThaiTokenizerLogic>,
)> {
    let mut source = segmenting_tokenizer_base_source(factory)?;
    let sentence_breaker = SENTENCE_PROTO.clone_box();
    check_buffer_size(buffer_size)?;
    source.add_attribute_interface::<dyn CharTermAttribute>()?;
    source.add_attribute_interface::<dyn OffsetAttribute>()?;
    if !*DBBI_AVAILABLE {
        return Err(LuceneError::unsupported_operation(
            "This JRE does not have support for Thai segmentation".to_string(),
        ));
    }
    let (min_dict_word_len, max_dict_word_len) = match user_dictionary.as_deref() {
        Some(dictionary) if !dictionary.is_empty() => {
            let (min_len, max_len) = dictionary.iter().fold((i32::MAX, 0), |(min, max), word| {
                let length = word.len() as i32;
                (min.min(length), max.max(length))
            });
            (min_len.max(1), max_len) // ignore empty string
        }
        _ => (0, 0),
    };
    let logic = ThaiTokenizerLogic {
        word_breaker: PROTO.proto.clone_box(),
        wrapper: CharArrayIterator::new_word_instance(),
        user_dictionary,
        min_dict_word_len,
        max_dict_word_len,
        sentence_start: 0,
        sentence_end: 0,
    };
    Ok((
        source,
        SegmentingTokenizerBaseAdapter::with_buffer_size(sentence_breaker, logic, buffer_size)?,
    ))
}

/// Creates a new ThaiTokenizer
///
/// Equivalent to `ThaiTokenizer()`, over
/// `TokenStream.DEFAULT_TOKEN_ATTRIBUTE_FACTORY`.
///
/// # Errors
///
/// As [`new_thai_tokenizer_with_factory`].
pub fn new_thai_tokenizer() -> Result<ThaiTokenizer> {
    new_thai_tokenizer_with_factory(default_token_attribute_factory())
}

/// Creates a new ThaiTokenizer, supplying the AttributeFactory
///
/// Equivalent to `ThaiTokenizer(AttributeFactory)`.
///
/// # Errors
///
/// `UnsupportedOperationException("This JRE does not have support for Thai
/// segmentation")` when [`DBBI_AVAILABLE`] is false, and what `factory`
/// raises for an attribute it cannot implement.
pub fn new_thai_tokenizer_with_factory(
    factory: Arc<dyn AttributeFactory>,
) -> Result<ThaiTokenizer> {
    new_thai_tokenizer_with_factory_and_dictionary(factory, None, DEFAULT_BUFFER_SIZE)
}

/// Creates a new ThaiTokenizer with a user dictionary and custom buffer size,
/// over `TokenStream.DEFAULT_TOKEN_ATTRIBUTE_FACTORY`.
///
/// * `user_dictionary`: custom dictionary of words, or `None` for the default
///   dictionary only
/// * `buffer_size`: internal buffer size in UTF-16 units
///
/// Equivalent to `ThaiTokenizer(CharArraySet, int)` (Lucene 10.6.0), and with
/// [`DEFAULT_BUFFER_SIZE`] or `None` to `ThaiTokenizer(CharArraySet)` and
/// `ThaiTokenizer(int)`.
///
/// # Errors
///
/// As [`new_thai_tokenizer_with_factory_and_dictionary`].
pub fn new_thai_tokenizer_with_dictionary(
    user_dictionary: Option<Arc<CharArraySet>>,
    buffer_size: i32,
) -> Result<ThaiTokenizer> {
    new_thai_tokenizer_with_factory_and_dictionary(
        default_token_attribute_factory(),
        user_dictionary,
        buffer_size,
    )
}

/// Creates a new ThaiTokenizer, supplying the AttributeFactory, user
/// dictionary, and buffer size.
///
/// * `user_dictionary`: custom dictionary of words, or `None` for the default
///   dictionary only
/// * `buffer_size`: internal buffer size in UTF-16 units
///
/// Equivalent to `ThaiTokenizer(AttributeFactory, CharArraySet, int)` (Lucene
/// 10.6.0), and with [`DEFAULT_BUFFER_SIZE`] to
/// `ThaiTokenizer(AttributeFactory, CharArraySet)`.
///
/// # Errors
///
/// `IllegalArgumentException("bufferSize must be > 0")` for a size below 1,
/// then as [`new_thai_tokenizer_with_factory`].
pub fn new_thai_tokenizer_with_factory_and_dictionary(
    factory: Arc<dyn AttributeFactory>,
    user_dictionary: Option<Arc<CharArraySet>>,
    buffer_size: i32,
) -> Result<ThaiTokenizer> {
    let (source, adapter) = thai_tokenizer_parts(factory, user_dictionary, buffer_size)?;
    Ok(Tokenizer::with_source(source, adapter))
}
