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

//! Constructs shingles (token n-grams) from a token stream, ported from
//! `org.apache.lucene.analysis.shingle.ShingleFilter`.

use std::borrow::Cow;
use std::collections::VecDeque;

use rucene::analysis::owned::{OwnedInput, TokenAttrs};
use rucene::analysis::tokenattributes::KeywordAttributeImpl;
use rucene::analysis::{
    AttributeHandle, CharTermAttribute, OffsetAttribute, PackedTokenAttributeImpl,
    PositionIncrementAttribute, PositionLengthAttribute, TokenFilter, TokenFilterLogic,
    TokenStream, TypeAttribute,
};
use rucene::error::{LuceneError, Result};
use rucene::util::attribute::AttributeImpl;
use rucene::util::attribute::{AttributeSource, CapturedState};

/// filler token for when positionIncrement is more than 1
///
/// Equivalent to `ShingleFilter.DEFAULT_FILLER_TOKEN`.
pub const DEFAULT_FILLER_TOKEN: &str = "_";

/// default maximum shingle size is 2.
///
/// Equivalent to `ShingleFilter.DEFAULT_MAX_SHINGLE_SIZE`.
pub const DEFAULT_MAX_SHINGLE_SIZE: i32 = 2;

/// default minimum shingle size is 2.
///
/// Equivalent to `ShingleFilter.DEFAULT_MIN_SHINGLE_SIZE`.
pub const DEFAULT_MIN_SHINGLE_SIZE: i32 = 2;

/// default token type attribute value is "shingle"
///
/// Equivalent to `ShingleFilter.DEFAULT_TOKEN_TYPE`.
pub const DEFAULT_TOKEN_TYPE: &str = "shingle";

/// The default string to use when joining adjacent tokens to form a shingle
///
/// Equivalent to `ShingleFilter.DEFAULT_TOKEN_SEPARATOR`.
pub const DEFAULT_TOKEN_SEPARATOR: &str = " ";

/// The attributes of the filter's own source that Java keeps in fields
/// (`termAtt`, `offsetAtt`, `posIncrAtt`, `posLenAtt`, `typeAtt`,
/// `ShingleFilter.java`), set by [`new_shingle_filter`].
///
/// PERF: held as handles, as Java holds the references, so a token costs no
/// attribute lookup by type (rmp #682: 945 ms of lookups per shingle run).
#[derive(Debug, Clone)]
struct SourceAttributes {
    term: AttributeHandle<dyn CharTermAttribute>,
    offset: AttributeHandle<dyn OffsetAttribute>,
    pos_incr: AttributeHandle<dyn PositionIncrementAttribute>,
    pos_len: AttributeHandle<dyn PositionLengthAttribute>,
    type_att: AttributeHandle<dyn TypeAttribute>,
    /// Whether one implementation provides the five attributes, as the
    /// default token attribute factory's `PackedTokenAttributeImpl` does, so
    /// that a shingle is written under one borrow of it.
    packed: bool,
}

impl SourceAttributes {
    fn new(
        term: AttributeHandle<dyn CharTermAttribute>,
        offset: AttributeHandle<dyn OffsetAttribute>,
        pos_incr: AttributeHandle<dyn PositionIncrementAttribute>,
        pos_len: AttributeHandle<dyn PositionLengthAttribute>,
        type_att: AttributeHandle<dyn TypeAttribute>,
    ) -> Self {
        let packed = term.same_impl_as(&offset)
            && term.same_impl_as(&pos_incr)
            && term.same_impl_as(&pos_len)
            && term.same_impl_as(&type_att);
        Self {
            term,
            offset,
            pos_incr,
            pos_len,
            type_att,
            packed,
        }
    }
}

/// `set_offset` on the `OffsetAttribute` of `source`, for a source whose
/// handle is not kept.
fn set_offset_of(source: &AttributeSource, start: i32, end: i32) {
    source
        .get_attribute_interface_mut::<dyn OffsetAttribute>()
        .expect("INVARIANT: the source holds an OffsetAttribute")
        .set_offset(start, end);
}

/// The body of [`ShingleFilter`]: what Lucene's `ShingleFilter` adds to
/// `TokenFilter`, with its setters.
#[derive(Debug)]
pub struct ShingleFilterLogic {
    /// The sequence of input stream tokens (or filler tokens, if necessary)
    /// that will be composed to form output shingles.
    input_window: VecDeque<InputWindowToken>,
    /// The number of input tokens in the next output token. This is the "n"
    /// in "token n-grams".
    gram_size: CircularSequence,
    /// Shingle and unigram text is composed here.
    gram_builder: Vec<u16>,
    /// The token type attribute value to use - default is "shingle"
    ///
    /// Java's `String tokenType` is a reference that every shingle's
    /// `typeAtt.setType(tokenType)` shares; the default constant is kept
    /// borrowed here so that setting it copies nothing.
    token_type: Cow<'static, str>,
    /// The string to use when joining adjacent tokens to form a shingle
    token_separator: String,
    /// The string to insert for each position at which there is no token
    /// (i.e., when position increment is greater than one).
    filler_token: Vec<u16>,
    /// By default, we output unigrams (individual tokens) as well as
    /// shingles (token n-grams).
    output_unigrams: bool,
    /// By default, we don't override behavior of outputUnigrams.
    output_unigrams_if_no_shingles: bool,
    /// maximum shingle size (number of tokens)
    max_shingle_size: i32,
    /// minimum shingle size (number of tokens)
    min_shingle_size: i32,
    /// The remaining number of filler tokens to be inserted into the input
    /// stream from which shingles are composed, to handle position
    /// increments greater than one.
    num_filler_tokens_to_insert: i32,
    /// When the next input stream token has a position increment greater
    /// than one, it is stored in this field until sufficient filler tokens
    /// have been inserted to account for the position increment.
    next_input_stream_token: Option<AttributeSource>,
    /// Whether or not there is a next input stream token.
    is_next_input_stream_token: bool,
    /// Whether at least one unigram or shingle has been output at the
    /// current position.
    is_output_here: bool,
    /// true if no shingles have been output yet (for
    /// outputUnigramsIfNoShingles).
    pub(crate) no_shingle_output: bool,
    /// Holds the State after input.end() was called, so we can restore it in
    /// our end() impl.
    end_state: Option<CapturedState>,
    exhausted: bool,
    /// The source's attribute handles; `None` only inside the constructor.
    atts: Option<SourceAttributes>,
}

impl ShingleFilterLogic {
    /// The handles of the source's attributes.
    #[inline]
    fn atts(&self) -> &SourceAttributes {
        self.atts
            .as_ref()
            .expect("INVARIANT: the constructor sets the attribute handles")
    }

    /// Set the type of the shingle tokens produced by this filter. (default:
    /// "shingle")
    ///
    /// Equivalent to `ShingleFilter.setTokenType(String)`; Java's
    /// `NullPointerException` for `null` has no counterpart.
    pub fn set_token_type(&mut self, token_type: impl Into<String>) {
        self.token_type = Cow::Owned(token_type.into());
    }

    /// Shall the output stream contain the input tokens (unigrams) as well
    /// as shingles? (default: true.)
    ///
    /// Equivalent to `ShingleFilter.setOutputUnigrams(boolean)`.
    pub fn set_output_unigrams(&mut self, output_unigrams: bool) {
        self.output_unigrams = output_unigrams;
        self.gram_size = CircularSequence::new(self.output_unigrams, self.min_shingle_size);
    }

    /// Shall we override the behavior of outputUnigrams==false for those
    /// times when no shingles are available (because there are fewer than
    /// minShingleSize tokens in the input stream)? (default: false.)
    ///
    /// Note that if outputUnigrams==true, then unigrams are always output,
    /// regardless of whether any shingles are available.
    ///
    /// Equivalent to `ShingleFilter.setOutputUnigramsIfNoShingles(boolean)`.
    pub fn set_output_unigrams_if_no_shingles(&mut self, output_unigrams_if_no_shingles: bool) {
        self.output_unigrams_if_no_shingles = output_unigrams_if_no_shingles;
    }

    /// Set the max shingle size (default: 2)
    ///
    /// Equivalent to `ShingleFilter.setMaxShingleSize(int)`.
    ///
    /// # Errors
    ///
    /// `IllegalArgumentException` "Max shingle size must be >= 2".
    pub fn set_max_shingle_size(&mut self, max_shingle_size: i32) -> Result<()> {
        if max_shingle_size < 2 {
            return Err(LuceneError::illegal_argument(
                "Max shingle size must be >= 2",
            ));
        }
        self.max_shingle_size = max_shingle_size;
        Ok(())
    }

    /// Set the min shingle size (default: 2).
    ///
    /// This method requires that the passed in minShingleSize is not greater
    /// than maxShingleSize, so make sure that maxShingleSize is set before
    /// calling this method.
    ///
    /// The unigram output option is independent of the min shingle size.
    ///
    /// Equivalent to `ShingleFilter.setMinShingleSize(int)`.
    ///
    /// # Errors
    ///
    /// `IllegalArgumentException` "Min shingle size must be >= 2" or "Min
    /// shingle size must be <= max shingle size".
    pub fn set_min_shingle_size(&mut self, min_shingle_size: i32) -> Result<()> {
        if min_shingle_size < 2 {
            return Err(LuceneError::illegal_argument(
                "Min shingle size must be >= 2",
            ));
        }
        if min_shingle_size > self.max_shingle_size {
            return Err(LuceneError::illegal_argument(
                "Min shingle size must be <= max shingle size",
            ));
        }
        self.min_shingle_size = min_shingle_size;
        self.gram_size = CircularSequence::new(self.output_unigrams, self.min_shingle_size);
        Ok(())
    }

    /// Sets the string to use when joining adjacent tokens to form a shingle
    ///
    /// Equivalent to `ShingleFilter.setTokenSeparator(String)`: `None` (Java's
    /// `null`) is the empty string.
    pub fn set_token_separator(&mut self, token_separator: Option<&str>) {
        self.token_separator = token_separator.unwrap_or("").to_string();
    }

    /// Sets the string to insert for each position at which there is no
    /// token (i.e., when position increment is greater than one).
    ///
    /// Equivalent to `ShingleFilter.setFillerToken(String)`: `None` (Java's
    /// `null`) is the empty string.
    pub fn set_filler_token(&mut self, filler_token: Option<&str>) {
        self.filler_token = filler_token.unwrap_or("").encode_utf16().collect();
    }

    /// Get the next token from the input stream.
    ///
    /// If the next token has `positionIncrement > 1`, `positionIncrement -
    /// 1` filler tokens are inserted first.
    ///
    /// Equivalent to the private `getNextToken(InputWindowToken)`: `target`
    /// is the token to fill (a new one when `None`); the filled token is
    /// returned, `None` at the end of the stream.
    fn get_next_token(
        &mut self,
        source: &AttributeSource,
        input: &mut dyn TokenStream,
        target: Option<InputWindowToken>,
    ) -> Result<Option<InputWindowToken>> {
        let new_target;
        if self.num_filler_tokens_to_insert > 0 {
            let next_input_stream_token = self
                .next_input_stream_token
                .as_ref()
                .expect("INVARIANT: filler tokens are inserted before a held token");
            let mut token = match target {
                None => InputWindowToken::new(next_input_stream_token.clone_attributes())?,
                Some(target) => {
                    next_input_stream_token.copy_to(&target.att_source)?;
                    target
                }
            };
            // A filler token occupies no space
            let start = token.offset_att.borrow().start_offset();
            token.offset_att.borrow_mut().set_offset(start, start);
            token.set_term(&self.filler_token);
            token.is_filler = true;
            self.num_filler_tokens_to_insert -= 1;
            new_target = Some(token);
        } else if self.is_next_input_stream_token {
            let next_input_stream_token = self
                .next_input_stream_token
                .as_ref()
                .expect("INVARIANT: the held token is set with its flag");
            let mut token = match target {
                None => InputWindowToken::new(next_input_stream_token.clone_attributes())?,
                Some(target) => {
                    next_input_stream_token.copy_to(&target.att_source)?;
                    target
                }
            };
            self.is_next_input_stream_token = false;
            token.is_filler = false;
            new_target = Some(token);
        } else if !self.exhausted {
            if input.increment_token()? {
                let mut token = match target {
                    None => InputWindowToken::new(source.clone_attributes())?,
                    Some(target) => {
                        source.copy_to(&target.att_source)?;
                        target
                    }
                };
                let position_increment = self.atts().pos_incr.borrow().get_position_increment();
                if position_increment > 1 {
                    // Each output shingle must contain at least one input token,
                    // so no more than (maxShingleSize - 1) filler tokens will be inserted.
                    self.num_filler_tokens_to_insert =
                        (position_increment - 1).min(self.max_shingle_size - 1);
                    // Save the current token as the next input stream token
                    match &self.next_input_stream_token {
                        None => self.next_input_stream_token = Some(source.clone_attributes()),
                        Some(next) => source.copy_to(next)?,
                    }
                    self.is_next_input_stream_token = true;
                    // A filler token occupies no space
                    let start = self.atts().offset.borrow().start_offset();
                    token.offset_att.borrow_mut().set_offset(start, start);
                    token.set_term(&self.filler_token);
                    token.is_filler = true;
                    self.num_filler_tokens_to_insert -= 1;
                } else {
                    token.is_filler = false;
                }
                new_target = Some(token);
            } else {
                self.exhausted = true;
                input.end()?;
                self.end_state = source.capture_state();
                let position_increment = self.atts().pos_incr.borrow().get_position_increment();
                self.num_filler_tokens_to_insert =
                    position_increment.min(self.max_shingle_size - 1);
                if self.num_filler_tokens_to_insert > 0 {
                    let mut next = AttributeSource::new_with_factory(source.attribute_factory());
                    next.add_attribute_interface::<dyn CharTermAttribute>()?;
                    next.add_attribute_interface::<dyn OffsetAttribute>()?;
                    let end = self.atts().offset.borrow().end_offset();
                    set_offset_of(&next, end, end);
                    self.next_input_stream_token = Some(next);
                    // Recurse/loop just once:
                    return self.get_next_token(source, input, target);
                } else {
                    new_target = None;
                }
            }
        } else {
            new_target = None;
        }
        Ok(new_target)
    }

    /// Fills `inputWindow` with input stream tokens, if available, shifting
    /// to the right if the window was previously full.
    ///
    /// Resets `gramSize` to its minimum value.
    ///
    /// Equivalent to the private `shiftInputWindow()`.
    fn shift_input_window(
        &mut self,
        source: &AttributeSource,
        input: &mut dyn TokenStream,
    ) -> Result<()> {
        let mut first_token = self.input_window.pop_front();
        while (self.input_window.len() as i32) < self.max_shingle_size {
            if let Some(token) = first_token.take() {
                // recycle the firstToken, if available
                match self.get_next_token(source, input, Some(token))? {
                    // the firstToken becomes the last
                    Some(token) => self.input_window.push_back(token),
                    None => break, // end of input stream
                }
            } else {
                match self.get_next_token(source, input, None)? {
                    Some(next_token) => self.input_window.push_back(next_token),
                    None => break, // end of input stream
                }
            }
        }
        if self.output_unigrams_if_no_shingles
            && self.no_shingle_output
            && self.gram_size.min_value > 1
            && (self.input_window.len() as i32) < self.min_shingle_size
        {
            self.gram_size.min_value = 1;
        }
        self.gram_size.reset();
        self.is_output_here = false;
        Ok(())
    }
}

impl TokenFilterLogic for ShingleFilterLogic {
    /// Equivalent to `ShingleFilter.incrementToken()`.
    fn increment_token(
        &mut self,
        source: &mut AttributeSource,
        input: &mut dyn TokenStream,
    ) -> Result<bool> {
        let mut token_available = false;
        let mut built_gram_size = 0;
        if self.gram_size.at_min_value()
            || (self.input_window.len() as i32) < self.gram_size.get_value()
        {
            self.shift_input_window(source, input)?;
            self.gram_builder.clear();
        } else {
            built_gram_size = self.gram_size.get_previous_value();
        }
        if self.input_window.len() as i32 >= self.gram_size.get_value() {
            let mut is_all_filler = true;
            let mut next_token: Option<usize> = None;
            let mut gram_num = 1;
            let mut index = 0;
            while index < self.input_window.len() && built_gram_size < self.gram_size.get_value() {
                next_token = Some(index);
                let token = &self.input_window[index];
                index += 1;
                if built_gram_size < gram_num {
                    if built_gram_size > 0 {
                        self.gram_builder
                            .extend(self.token_separator.encode_utf16());
                    }
                    // `gramBuilder.append(nextToken.termAtt.buffer(), 0,
                    // nextToken.termAtt.length())`, from the borrowed buffer.
                    let term = token.term_att.borrow();
                    self.gram_builder
                        .extend_from_slice(&term.buffer()[..term.length()]);
                    built_gram_size += 1;
                }
                if is_all_filler && token.is_filler {
                    if gram_num == self.gram_size.get_value() {
                        self.gram_size
                            .advance(self.min_shingle_size, self.max_shingle_size);
                    }
                } else {
                    is_all_filler = false;
                }
                gram_num += 1;
            }
            if !is_all_filler && built_gram_size == self.gram_size.get_value() {
                self.input_window
                    .front()
                    .expect("INVARIANT: the window holds the gram's tokens")
                    .att_source
                    .copy_to(source)?;
                let atts = self
                    .atts
                    .as_ref()
                    .expect("INVARIANT: the constructor sets the attribute handles");
                let position_increment = if self.is_output_here { 0 } else { 1 };
                let next_token =
                    &self.input_window[next_token.expect("INVARIANT: the loop ran at least once")];
                let position_length = if self.output_unigrams {
                    built_gram_size
                } else {
                    // position length for this token is the number of position created by shingles of smaller
                    // size.
                    1.max((built_gram_size - self.min_shingle_size) + 1)
                };
                let is_shingle = self.gram_size.get_value() > 1;
                let mut written = false;
                if atts.packed {
                    // PERF: the default factory's `PackedTokenAttributeImpl`
                    // provides the five attributes: the shingle is written
                    // under one borrow, through the concrete type, statically
                    // (rmp #682 devirtualisation; same writes, same order).
                    // Any other implementation takes the per-attribute path.
                    let mut att = atts.term.borrow_impl_mut();
                    if let Some(packed) =
                        att.as_any_mut().downcast_mut::<PackedTokenAttributeImpl>()
                    {
                        packed.set_position_increment(position_increment);
                        packed.copy_buffer(&self.gram_builder, 0, self.gram_builder.len());
                        if is_shingle {
                            match &self.token_type {
                                Cow::Borrowed(token_type) => packed.set_type_static(token_type),
                                Cow::Owned(token_type) => packed.set_type(token_type.clone()),
                            }
                        }
                        let end_offset = next_token.offset_att.borrow().end_offset();
                        let start_offset = packed.start_offset();
                        packed.set_offset(start_offset, end_offset);
                        packed.set_position_length(position_length);
                        written = true;
                    }
                }
                if !written {
                    atts.pos_incr
                        .borrow_mut()
                        .set_position_increment(position_increment);
                    atts.term.borrow_mut().copy_buffer(
                        &self.gram_builder,
                        0,
                        self.gram_builder.len(),
                    );
                    if is_shingle {
                        let mut type_att = atts.type_att.borrow_mut();
                        // PERF: the default type is set as the constant, with no
                        // `String` allocation per shingle (nor per later copy).
                        match &self.token_type {
                            Cow::Borrowed(token_type) => type_att.set_type_static(token_type),
                            Cow::Owned(token_type) => type_att.set_type(token_type.clone()),
                        }
                    }
                    let end_offset = next_token.offset_att.borrow().end_offset();
                    {
                        let mut offset = atts.offset.borrow_mut();
                        let start_offset = offset.start_offset();
                        offset.set_offset(start_offset, end_offset);
                    }
                    atts.pos_len
                        .borrow_mut()
                        .set_position_length(position_length);
                }
                if is_shingle {
                    self.no_shingle_output = false;
                }
                self.is_output_here = true;
                self.gram_size
                    .advance(self.min_shingle_size, self.max_shingle_size);
                token_available = true;
            }
        }
        Ok(token_available)
    }

    /// Equivalent to `ShingleFilter.end()`.
    fn end(&mut self, source: &mut AttributeSource, input: &mut dyn TokenStream) -> Result<()> {
        if !self.exhausted {
            input.end()
        } else {
            if let Some(end_state) = &self.end_state {
                source.restore_state(end_state)?;
            }
            Ok(())
        }
    }

    /// Equivalent to `ShingleFilter.reset()`.
    fn reset(&mut self, _source: &mut AttributeSource, input: &mut dyn TokenStream) -> Result<()> {
        input.reset()?;
        self.gram_size.reset();
        self.input_window.clear();
        self.next_input_stream_token = None;
        self.is_next_input_stream_token = false;
        self.num_filler_tokens_to_insert = 0;
        self.is_output_here = false;
        self.no_shingle_output = true;
        self.exhausted = false;
        self.end_state = None;
        if self.output_unigrams_if_no_shingles && !self.output_unigrams {
            // Fix up gramSize if minValue was reset for outputUnigramsIfNoShingles
            self.gram_size.min_value = self.min_shingle_size;
        }
        Ok(())
    }
}

/// A ShingleFilter constructs shingles (token n-grams) from a token stream.
/// In other words, it creates combinations of tokens as a single token.
///
/// For example, the sentence "please divide this sentence into shingles"
/// might be tokenized into shingles "please divide", "divide this", "this
/// sentence", "sentence into", and "into shingles".
///
/// This filter handles position increments > 1 by inserting filler tokens
/// (tokens with termtext "_"). It does not handle a position increment of 0.
///
/// Equivalent to `org.apache.lucene.analysis.shingle.ShingleFilter`; its
/// setters are those of [`ShingleFilterLogic`], reached through
/// [`TokenFilter::logic_mut`].
pub type ShingleFilter = TokenFilter<ShingleFilterLogic>;

/// Constructs a ShingleFilter with the specified shingle size from the
/// `TokenStream` `input`
///
/// * `input` input stream
/// * `min_shingle_size` minimum shingle size produced by the filter.
/// * `max_shingle_size` maximum shingle size produced by the filter.
///
/// Equivalent to `ShingleFilter(TokenStream, int, int)`, which adds the
/// `CharTermAttribute`, `OffsetAttribute`, `PositionIncrementAttribute`,
/// `PositionLengthAttribute` and `TypeAttribute`.
///
/// # Errors
///
/// What the stream's attribute factory raises for an interface it cannot
/// implement, as Java's `addAttribute` throws, and what
/// [`ShingleFilterLogic::set_max_shingle_size`] and
/// [`ShingleFilterLogic::set_min_shingle_size`] return.
pub fn new_shingle_filter(
    input: Box<dyn TokenStream>,
    min_shingle_size: i32,
    max_shingle_size: i32,
) -> Result<ShingleFilter> {
    let logic = ShingleFilterLogic {
        input_window: VecDeque::new(),
        // Java's field is `null` until `setMinShingleSize` sets it below.
        gram_size: CircularSequence::new(true, 0),
        gram_builder: Vec::new(),
        token_type: Cow::Borrowed(DEFAULT_TOKEN_TYPE),
        token_separator: DEFAULT_TOKEN_SEPARATOR.to_string(),
        filler_token: DEFAULT_FILLER_TOKEN.encode_utf16().collect(),
        output_unigrams: true,
        output_unigrams_if_no_shingles: false,
        max_shingle_size: 0,
        min_shingle_size: 0,
        num_filler_tokens_to_insert: 0,
        next_input_stream_token: None,
        is_next_input_stream_token: false,
        is_output_here: false,
        no_shingle_output: true,
        end_state: None,
        exhausted: false,
        atts: None,
    };
    let mut filter = TokenFilter::new(input, logic);
    let source = filter.attribute_source_mut();
    let atts = SourceAttributes::new(
        AttributeHandle::add(source)?,
        AttributeHandle::add(source)?,
        AttributeHandle::add(source)?,
        AttributeHandle::add(source)?,
        AttributeHandle::add(source)?,
    );
    filter.logic_mut().atts = Some(atts);
    filter.logic_mut().set_max_shingle_size(max_shingle_size)?;
    filter.logic_mut().set_min_shingle_size(min_shingle_size)?;
    Ok(filter)
}

/// Constructs a ShingleFilter with the specified shingle size from the
/// `TokenStream` `input`
///
/// * `input` input stream
/// * `max_shingle_size` maximum shingle size produced by the filter.
///
/// Equivalent to `ShingleFilter(TokenStream, int)`, `this(input,
/// DEFAULT_MIN_SHINGLE_SIZE, maxShingleSize)`.
///
/// # Errors
///
/// As [`new_shingle_filter`].
pub fn new_shingle_filter_with_max(
    input: Box<dyn TokenStream>,
    max_shingle_size: i32,
) -> Result<ShingleFilter> {
    new_shingle_filter(input, DEFAULT_MIN_SHINGLE_SIZE, max_shingle_size)
}

/// Construct a ShingleFilter with default shingle size: 2.
///
/// Equivalent to `ShingleFilter(TokenStream)`.
///
/// # Errors
///
/// As [`new_shingle_filter`].
pub fn new_shingle_filter_default(input: Box<dyn TokenStream>) -> Result<ShingleFilter> {
    new_shingle_filter(input, DEFAULT_MIN_SHINGLE_SIZE, DEFAULT_MAX_SHINGLE_SIZE)
}

/// Construct a ShingleFilter with the specified token type for shingle
/// tokens and the default shingle size: 2
///
/// Equivalent to `ShingleFilter(TokenStream, String)`.
///
/// # Errors
///
/// As [`new_shingle_filter`].
pub fn new_shingle_filter_with_token_type(
    input: Box<dyn TokenStream>,
    token_type: &str,
) -> Result<ShingleFilter> {
    let mut filter = new_shingle_filter(input, DEFAULT_MIN_SHINGLE_SIZE, DEFAULT_MAX_SHINGLE_SIZE)?;
    filter.logic_mut().set_token_type(token_type);
    Ok(filter)
}

/// An instance of this class is used to maintain the number of input stream
/// tokens that will be used to compose the next unigram or shingle:
/// `gramSize`.
///
/// `gramSize` will take on values from the circular sequence **{ [ 1, ]
/// minShingleSize [ , ... , maxShingleSize ] }**.
///
/// 1 is included in the circular sequence only if outputUnigrams = true.
///
/// Equivalent to `org.apache.lucene.analysis.shingle.ShingleFilter$CircularSequence`,
/// an inner class: the outer fields it reads (`outputUnigrams`,
/// `minShingleSize`, `maxShingleSize`) are passed to the constructor and to
/// [`advance`](Self::advance).
#[derive(Debug, Clone)]
pub(crate) struct CircularSequence {
    value: i32,
    previous_value: i32,
    min_value: i32,
}

impl CircularSequence {
    /// Equivalent to `CircularSequence()`.
    fn new(output_unigrams: bool, min_shingle_size: i32) -> Self {
        let mut sequence = Self {
            value: 0,
            previous_value: 0,
            min_value: if output_unigrams { 1 } else { min_shingle_size },
        };
        sequence.reset();
        sequence
    }

    /// the current value.
    ///
    /// Equivalent to `getValue()`.
    fn get_value(&self) -> i32 {
        self.value
    }

    /// Increments this circular number's value to the next member in the
    /// circular sequence `gramSize` will take on values from the circular
    /// sequence **{ [ 1, ] minShingleSize [ , ... , maxShingleSize ] }**.
    ///
    /// 1 is included in the circular sequence only if outputUnigrams = true.
    ///
    /// Equivalent to `advance()`.
    fn advance(&mut self, min_shingle_size: i32, max_shingle_size: i32) {
        self.previous_value = self.value;
        if self.value == 1 {
            self.value = min_shingle_size;
        } else if self.value == max_shingle_size {
            self.reset();
        } else {
            self.value += 1;
        }
    }

    /// Sets this circular number's value to the first member of the circular
    /// sequence
    ///
    /// Equivalent to `reset()`.
    fn reset(&mut self) {
        self.value = self.min_value;
        self.previous_value = self.min_value;
    }

    /// Returns true if the current value is the first member of the circular
    /// sequence.
    ///
    /// If outputUnigrams = true, the first member of the circular sequence
    /// will be 1; otherwise, it will be minShingleSize.
    ///
    /// Equivalent to `atMinValue()`.
    fn at_min_value(&self) -> bool {
        self.value == self.min_value
    }

    /// the value this instance had before the last advance() call
    ///
    /// Equivalent to `getPreviousValue()`.
    fn get_previous_value(&self) -> i32 {
        self.previous_value
    }
}

/// A token of the input window: its attributes and whether it is a filler.
///
/// Equivalent to `org.apache.lucene.analysis.shingle.ShingleFilter$InputWindowToken`,
/// with its `termAtt` and `offsetAtt` fields.
#[derive(Debug)]
pub(crate) struct InputWindowToken {
    att_source: AttributeSource,
    term_att: AttributeHandle<dyn CharTermAttribute>,
    offset_att: AttributeHandle<dyn OffsetAttribute>,
    is_filler: bool,
}

impl InputWindowToken {
    /// Equivalent to `InputWindowToken(AttributeSource)`: `termAtt =
    /// attSource.getAttribute(CharTermAttribute.class)` and `offsetAtt =
    /// attSource.getAttribute(OffsetAttribute.class)`.
    ///
    /// # Errors
    ///
    /// The `NullPointerException` Java raises on first use when the source
    /// lacks one of the two attributes.
    fn new(att_source: AttributeSource) -> Result<Self> {
        let term_att = AttributeHandle::get(&att_source).ok_or_else(LuceneError::null_pointer)?;
        let offset_att = AttributeHandle::get(&att_source).ok_or_else(LuceneError::null_pointer)?;
        Ok(Self {
            att_source,
            term_att,
            offset_att,
            is_filler: false,
        })
    }

    /// `termAtt.copyBuffer(buffer, 0, buffer.length)`.
    fn set_term(&mut self, buffer: &[u16]) {
        self.term_att
            .borrow_mut()
            .copy_buffer(buffer, 0, buffer.len());
    }
}

// -----------------------------------------------------------------------------
// OwnedShingleFilter (rmp #679/#682 owned stream)
// -----------------------------------------------------------------------------

/// The attribute state of one token of an owned chain: what
/// `AttributeSource.cloneAttributes()` and `captureState()` hold for a source
/// whose implementations are the default factory's packed one and, when a
/// stage added it, a `KeywordAttributeImpl`.
#[derive(Debug, Clone)]
struct OwnedState {
    packed: PackedTokenAttributeImpl,
    keyword: Option<KeywordAttributeImpl>,
}

impl OwnedState {
    /// `source.cloneAttributes()` (`AttributeSource.java:431-448`).
    fn of(attrs: &TokenAttrs<'_>) -> Self {
        Self {
            packed: attrs.term.clone(),
            keyword: attrs.keyword.as_deref().cloned(),
        }
    }

    /// The source `ShingleFilter.getNextToken` builds at the end of the
    /// input for the trailing fillers: a new `AttributeSource` with a
    /// `CharTermAttribute` and an `OffsetAttribute`, one packed
    /// implementation (`ShingleFilter.java:380-388`).
    fn end_filler(end: i32) -> Self {
        let mut packed = PackedTokenAttributeImpl::new();
        packed.set_offset(end, end);
        Self {
            packed,
            keyword: None,
        }
    }

    /// `this.copyTo(target)` (`AttributeSource.java:457-468`): every
    /// implementation of this state into the target's of the same class.
    fn copy_to_state(&self, target: &mut OwnedState) -> Result<()> {
        AttributeImpl::copy_to(&self.packed, &mut target.packed);
        if let Some(keyword) = &self.keyword {
            let Some(target) = target.keyword.as_mut() else {
                return Err(missing_in_target());
            };
            AttributeImpl::copy_to(keyword, target);
        }
        Ok(())
    }

    /// `this.copyTo(source)` into the chain's attributes.
    fn copy_to_attrs(&self, attrs: &mut TokenAttrs<'_>) -> Result<()> {
        AttributeImpl::copy_to(&self.packed, attrs.term);
        if let Some(keyword) = &self.keyword {
            let Some(target) = attrs.keyword.as_deref_mut() else {
                return Err(missing_in_target());
            };
            AttributeImpl::copy_to(keyword, target);
        }
        Ok(())
    }

    /// `source.copyTo(this)`.
    fn copy_from_attrs(&mut self, attrs: &TokenAttrs<'_>) -> Result<()> {
        AttributeImpl::copy_to(&*attrs.term, &mut self.packed);
        if let Some(keyword) = attrs.keyword.as_deref() {
            let Some(target) = self.keyword.as_mut() else {
                return Err(missing_in_target());
            };
            AttributeImpl::copy_to(keyword, target);
        }
        Ok(())
    }
}

/// The `IllegalArgumentException` of `AttributeSource.copyTo` for a target
/// without the `KeywordAttributeImpl` the source holds.
fn missing_in_target() -> LuceneError {
    LuceneError::illegal_argument(format!(
        "This AttributeSource contains AttributeImpl of type {:?} that is not in the target",
        std::any::TypeId::of::<KeywordAttributeImpl>()
    ))
}

/// A token of the owned filter's input window: `InputWindowToken`
/// (`ShingleFilter.java:544-555`) over an [`OwnedState`].
#[derive(Debug)]
struct OwnedWindowToken {
    state: OwnedState,
    is_filler: bool,
}

impl OwnedWindowToken {
    /// `termAtt.copyBuffer(buffer, 0, buffer.length)`.
    fn set_term(&mut self, buffer: &[u16]) {
        self.state.packed.copy_buffer(buffer, 0, buffer.len());
    }
}

/// `ShingleFilter` as an owned stage (see [`rucene::analysis::owned`]): the
/// same window, fillers and output as [`ShingleFilterLogic`], with each
/// window token's attribute state held as a value.
#[doc(hidden)]
#[derive(Debug)]
pub struct OwnedShingleFilter {
    input_window: VecDeque<OwnedWindowToken>,
    gram_size: CircularSequence,
    gram_builder: Vec<u16>,
    token_type: Cow<'static, str>,
    token_separator: String,
    filler_token: Vec<u16>,
    output_unigrams: bool,
    output_unigrams_if_no_shingles: bool,
    max_shingle_size: i32,
    min_shingle_size: i32,
    num_filler_tokens_to_insert: i32,
    next_input_stream_token: Option<OwnedState>,
    is_next_input_stream_token: bool,
    is_output_here: bool,
    no_shingle_output: bool,
    end_state: Option<OwnedState>,
    exhausted: bool,
}

impl OwnedShingleFilter {
    /// The stage of `new ShingleFilter(input, minShingleSize,
    /// maxShingleSize)` (`ShingleFilter.java:135-145`).
    ///
    /// # Errors
    ///
    /// What `setMaxShingleSize` and `setMinShingleSize` raise.
    pub fn new(min_shingle_size: i32, max_shingle_size: i32) -> Result<Self> {
        let mut filter = Self {
            input_window: VecDeque::new(),
            gram_size: CircularSequence::new(true, 0),
            gram_builder: Vec::new(),
            token_type: Cow::Borrowed(DEFAULT_TOKEN_TYPE),
            token_separator: DEFAULT_TOKEN_SEPARATOR.to_string(),
            filler_token: DEFAULT_FILLER_TOKEN.encode_utf16().collect(),
            output_unigrams: true,
            output_unigrams_if_no_shingles: false,
            max_shingle_size: 0,
            min_shingle_size: 0,
            num_filler_tokens_to_insert: 0,
            next_input_stream_token: None,
            is_next_input_stream_token: false,
            is_output_here: false,
            no_shingle_output: true,
            end_state: None,
            exhausted: false,
        };
        filter.set_max_shingle_size(max_shingle_size)?;
        filter.set_min_shingle_size(min_shingle_size)?;
        Ok(filter)
    }

    /// `setTokenType(String)`.
    pub fn set_token_type(&mut self, token_type: impl Into<String>) {
        self.token_type = Cow::Owned(token_type.into());
    }

    /// `setOutputUnigrams(boolean)`.
    pub fn set_output_unigrams(&mut self, output_unigrams: bool) {
        self.output_unigrams = output_unigrams;
        self.gram_size = CircularSequence::new(self.output_unigrams, self.min_shingle_size);
    }

    /// `setOutputUnigramsIfNoShingles(boolean)`.
    pub fn set_output_unigrams_if_no_shingles(&mut self, output_unigrams_if_no_shingles: bool) {
        self.output_unigrams_if_no_shingles = output_unigrams_if_no_shingles;
    }

    /// `setMaxShingleSize(int)`.
    ///
    /// # Errors
    ///
    /// "Max shingle size must be >= 2".
    pub fn set_max_shingle_size(&mut self, max_shingle_size: i32) -> Result<()> {
        if max_shingle_size < 2 {
            return Err(LuceneError::illegal_argument(
                "Max shingle size must be >= 2",
            ));
        }
        self.max_shingle_size = max_shingle_size;
        Ok(())
    }

    /// `setMinShingleSize(int)`.
    ///
    /// # Errors
    ///
    /// "Min shingle size must be >= 2" or "Min shingle size must be <= max
    /// shingle size".
    pub fn set_min_shingle_size(&mut self, min_shingle_size: i32) -> Result<()> {
        if min_shingle_size < 2 {
            return Err(LuceneError::illegal_argument(
                "Min shingle size must be >= 2",
            ));
        }
        if min_shingle_size > self.max_shingle_size {
            return Err(LuceneError::illegal_argument(
                "Min shingle size must be <= max shingle size",
            ));
        }
        self.min_shingle_size = min_shingle_size;
        self.gram_size = CircularSequence::new(self.output_unigrams, self.min_shingle_size);
        Ok(())
    }

    /// `setTokenSeparator(String)`; `None` is the empty string.
    pub fn set_token_separator(&mut self, token_separator: Option<&str>) {
        self.token_separator = token_separator.unwrap_or("").to_string();
    }

    /// `setFillerToken(String)`; `None` is the empty string.
    pub fn set_filler_token(&mut self, filler_token: Option<&str>) {
        self.filler_token = filler_token.unwrap_or("").encode_utf16().collect();
    }

    /// `getNextToken(InputWindowToken)` (`ShingleFilter.java:328-397`).
    fn get_next_token(
        &mut self,
        attrs: &mut TokenAttrs<'_>,
        input: &mut dyn OwnedInput,
        target: Option<OwnedWindowToken>,
    ) -> Result<Option<OwnedWindowToken>> {
        let new_target;
        if self.num_filler_tokens_to_insert > 0 {
            let next_input_stream_token = self
                .next_input_stream_token
                .as_ref()
                .expect("INVARIANT: filler tokens are inserted before a held token");
            let mut token = match target {
                None => OwnedWindowToken {
                    state: next_input_stream_token.clone(),
                    is_filler: false,
                },
                Some(mut target) => {
                    next_input_stream_token.copy_to_state(&mut target.state)?;
                    target
                }
            };
            // A filler token occupies no space
            let start = token.state.packed.start_offset();
            token.state.packed.set_offset(start, start);
            token.set_term(&self.filler_token);
            token.is_filler = true;
            self.num_filler_tokens_to_insert -= 1;
            new_target = Some(token);
        } else if self.is_next_input_stream_token {
            let next_input_stream_token = self
                .next_input_stream_token
                .as_ref()
                .expect("INVARIANT: the held token is set with its flag");
            let mut token = match target {
                None => OwnedWindowToken {
                    state: next_input_stream_token.clone(),
                    is_filler: false,
                },
                Some(mut target) => {
                    next_input_stream_token.copy_to_state(&mut target.state)?;
                    target
                }
            };
            self.is_next_input_stream_token = false;
            token.is_filler = false;
            new_target = Some(token);
        } else if !self.exhausted {
            if input.increment_token(attrs)? {
                let mut token = match target {
                    None => OwnedWindowToken {
                        state: OwnedState::of(attrs),
                        is_filler: false,
                    },
                    Some(mut target) => {
                        target.state.copy_from_attrs(attrs)?;
                        target
                    }
                };
                let position_increment = attrs.term.get_position_increment();
                if position_increment > 1 {
                    // Each output shingle must contain at least one input token,
                    // so no more than (maxShingleSize - 1) filler tokens will be inserted.
                    self.num_filler_tokens_to_insert =
                        (position_increment - 1).min(self.max_shingle_size - 1);
                    // Save the current token as the next input stream token
                    match &mut self.next_input_stream_token {
                        None => self.next_input_stream_token = Some(OwnedState::of(attrs)),
                        Some(next) => next.copy_from_attrs(attrs)?,
                    }
                    self.is_next_input_stream_token = true;
                    // A filler token occupies no space
                    let start = attrs.term.start_offset();
                    token.state.packed.set_offset(start, start);
                    token.set_term(&self.filler_token);
                    token.is_filler = true;
                    self.num_filler_tokens_to_insert -= 1;
                } else {
                    token.is_filler = false;
                }
                new_target = Some(token);
            } else {
                self.exhausted = true;
                input.end(attrs)?;
                self.end_state = Some(OwnedState::of(attrs));
                let position_increment = attrs.term.get_position_increment();
                self.num_filler_tokens_to_insert =
                    position_increment.min(self.max_shingle_size - 1);
                if self.num_filler_tokens_to_insert > 0 {
                    let end = attrs.term.end_offset();
                    self.next_input_stream_token = Some(OwnedState::end_filler(end));
                    // Recurse/loop just once:
                    return self.get_next_token(attrs, input, target);
                } else {
                    new_target = None;
                }
            }
        } else {
            new_target = None;
        }
        Ok(new_target)
    }

    /// `shiftInputWindow()` (`ShingleFilter.java:416-446`).
    fn shift_input_window(
        &mut self,
        attrs: &mut TokenAttrs<'_>,
        input: &mut dyn OwnedInput,
    ) -> Result<()> {
        let mut first_token = self.input_window.pop_front();
        while (self.input_window.len() as i32) < self.max_shingle_size {
            if let Some(token) = first_token.take() {
                // recycle the firstToken, if available
                match self.get_next_token(attrs, input, Some(token))? {
                    // the firstToken becomes the last
                    Some(token) => self.input_window.push_back(token),
                    None => break, // end of input stream
                }
            } else {
                match self.get_next_token(attrs, input, None)? {
                    Some(next_token) => self.input_window.push_back(next_token),
                    None => break, // end of input stream
                }
            }
        }
        if self.output_unigrams_if_no_shingles
            && self.no_shingle_output
            && self.gram_size.min_value > 1
            && (self.input_window.len() as i32) < self.min_shingle_size
        {
            self.gram_size.min_value = 1;
        }
        self.gram_size.reset();
        self.is_output_here = false;
        Ok(())
    }
}

impl rucene::analysis::owned::OwnedTokenFilter for OwnedShingleFilter {
    /// `ShingleFilter.incrementToken()` (`ShingleFilter.java:262-314`).
    fn increment_token(
        &mut self,
        attrs: &mut TokenAttrs<'_>,
        input: &mut dyn OwnedInput,
    ) -> Result<bool> {
        let mut token_available = false;
        let mut built_gram_size = 0;
        if self.gram_size.at_min_value()
            || (self.input_window.len() as i32) < self.gram_size.get_value()
        {
            self.shift_input_window(attrs, input)?;
            self.gram_builder.clear();
        } else {
            built_gram_size = self.gram_size.get_previous_value();
        }
        if self.input_window.len() as i32 >= self.gram_size.get_value() {
            let mut is_all_filler = true;
            let mut next_token: Option<usize> = None;
            let mut gram_num = 1;
            let mut index = 0;
            while index < self.input_window.len() && built_gram_size < self.gram_size.get_value() {
                next_token = Some(index);
                let token = &self.input_window[index];
                index += 1;
                if built_gram_size < gram_num {
                    if built_gram_size > 0 {
                        self.gram_builder
                            .extend(self.token_separator.encode_utf16());
                    }
                    let term = &token.state.packed;
                    self.gram_builder
                        .extend_from_slice(&term.buffer()[..term.length()]);
                    built_gram_size += 1;
                }
                if is_all_filler && token.is_filler {
                    if gram_num == self.gram_size.get_value() {
                        self.gram_size
                            .advance(self.min_shingle_size, self.max_shingle_size);
                    }
                } else {
                    is_all_filler = false;
                }
                gram_num += 1;
            }
            if !is_all_filler && built_gram_size == self.gram_size.get_value() {
                self.input_window
                    .front()
                    .expect("INVARIANT: the window holds the gram's tokens")
                    .state
                    .copy_to_attrs(attrs)?;
                let position_increment = if self.is_output_here { 0 } else { 1 };
                let next_token =
                    &self.input_window[next_token.expect("INVARIANT: the loop ran at least once")];
                let position_length = if self.output_unigrams {
                    built_gram_size
                } else {
                    // position length for this token is the number of position created by shingles of smaller
                    // size.
                    1.max((built_gram_size - self.min_shingle_size) + 1)
                };
                let is_shingle = self.gram_size.get_value() > 1;
                let packed = &mut *attrs.term;
                packed.set_position_increment(position_increment);
                packed.copy_buffer(&self.gram_builder, 0, self.gram_builder.len());
                if is_shingle {
                    match &self.token_type {
                        Cow::Borrowed(token_type) => packed.set_type_static(token_type),
                        Cow::Owned(token_type) => packed.set_type(token_type.clone()),
                    }
                }
                let end_offset = next_token.state.packed.end_offset();
                let start_offset = packed.start_offset();
                packed.set_offset(start_offset, end_offset);
                packed.set_position_length(position_length);
                if is_shingle {
                    self.no_shingle_output = false;
                }
                self.is_output_here = true;
                self.gram_size
                    .advance(self.min_shingle_size, self.max_shingle_size);
                token_available = true;
            }
        }
        Ok(token_available)
    }

    /// `ShingleFilter.end()` (`ShingleFilter.java:400-406`).
    fn end(&mut self, attrs: &mut TokenAttrs<'_>, input: &mut dyn OwnedInput) -> Result<()> {
        if !self.exhausted {
            input.end(attrs)
        } else {
            if let Some(end_state) = &self.end_state {
                end_state.copy_to_attrs(attrs)?;
            }
            Ok(())
        }
    }

    /// `ShingleFilter.reset()` (`ShingleFilter.java:449-464`), after the
    /// stages below.
    fn reset(&mut self) -> Result<()> {
        self.gram_size.reset();
        self.input_window.clear();
        self.next_input_stream_token = None;
        self.is_next_input_stream_token = false;
        self.num_filler_tokens_to_insert = 0;
        self.is_output_here = false;
        self.no_shingle_output = true;
        self.exhausted = false;
        self.end_state = None;
        if self.output_unigrams_if_no_shingles && !self.output_unigrams {
            // Fix up gramSize if minValue was reset for outputUnigramsIfNoShingles
            self.gram_size.min_value = self.min_shingle_size;
        }
        Ok(())
    }
}
