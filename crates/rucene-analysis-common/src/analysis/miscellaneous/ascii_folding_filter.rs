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
//! Converts alphabetic, numeric, and symbolic Unicode characters to their
//! ASCII equivalents, ported from
//! `org.apache.lucene.analysis.miscellaneous.ASCIIFoldingFilter`.
//!
//! The body of [`fold_to_ascii`] is generated from the Java `switch` by
//! `tools/translate/ascii_folding_filter.py`; do not edit it by hand.

use rucene::analysis::{
    AttributeHandle, CharTermAttribute, PositionIncrementAttribute, TokenFilter, TokenFilterLogic,
    TokenStream,
};
use rucene::error::Result;
use rucene::util::attribute::{AttributeSource, CapturedState};
use rucene::util::ArrayUtil;

/// `Character.BYTES`, the size `ArrayUtil.oversize` is given for Java's
/// `char[] output`.
const CHARACTER_BYTES: usize = 2;

/// The body of [`ASCIIFoldingFilter`]: what Lucene's `ASCIIFoldingFilter`
/// adds to `TokenFilter`.
#[derive(Debug)]
pub struct ASCIIFoldingFilterLogic {
    preserve_original: bool,
    output: Vec<u16>,
    output_pos: usize,
    state: Option<CapturedState>,
    /// `private final CharTermAttribute termAtt = addAttribute(CharTermAttribute.class)`.
    term_att: AttributeHandle<dyn CharTermAttribute>,
    /// `private final PositionIncrementAttribute posIncAttr =
    /// addAttribute(PositionIncrementAttribute.class)`.
    pos_inc_attr: AttributeHandle<dyn PositionIncrementAttribute>,
}

impl ASCIIFoldingFilterLogic {
    /// Does the filter preserve the original tokens?
    ///
    /// Equivalent to `ASCIIFoldingFilter.isPreserveOriginal()`.
    pub fn is_preserve_original(&self) -> bool {
        self.preserve_original
    }

    /// Converts characters above ASCII to their ASCII equivalents. For
    /// example, accents are removed from accented characters. `input` is the
    /// string to fold, `length` the number of characters in it; the result is
    /// left in the filter's output buffer and, when the original token must be
    /// preserved, the state of `source` is captured.
    ///
    /// Equivalent to `ASCIIFoldingFilter.foldToASCII(char[], int)`, over
    /// UTF-16 units.
    pub fn fold_to_ascii_term(&mut self, source: &AttributeSource, input: &[u16], length: usize) {
        if Self::fold_into_output(
            &mut self.output,
            &mut self.output_pos,
            self.preserve_original,
            input,
            length,
        ) {
            self.state = source.capture_state();
        }
    }

    /// The folding half of [`fold_to_ascii_term`](Self::fold_to_ascii_term):
    /// folds `input` into the output buffer and answers whether the original
    /// token must be preserved, whose state the caller then captures.
    ///
    /// The fields are passed one by one so that `input` may be borrowed from
    /// the filter's own term attribute.
    fn fold_into_output(
        output: &mut Vec<u16>,
        output_pos: &mut usize,
        preserve_original: bool,
        input: &[u16],
        length: usize,
    ) -> bool {
        // Worst-case length required:
        let max_size_needed = 4 * length;
        if output.len() < max_size_needed {
            *output = vec![0u16; ArrayUtil::oversize(max_size_needed, CHARACTER_BYTES)];
        }

        *output_pos = fold_to_ascii(input, 0, output, 0, length);
        preserve_original && Self::need_to_preserve(output, *output_pos, input, length)
    }

    /// Check if foldToASCII generated a different token.
    ///
    /// Equivalent to the private `ASCIIFoldingFilter.needToPreserve(char[], int)`.
    fn need_to_preserve(
        output: &[u16],
        output_pos: usize,
        input: &[u16],
        input_length: usize,
    ) -> bool {
        if input_length != output_pos {
            return true;
        }
        input[..input_length]
            .iter()
            .zip(&output[..input_length])
            .any(|(i, o)| i != o)
    }
}

impl TokenFilterLogic for ASCIIFoldingFilterLogic {
    /// Equivalent to `ASCIIFoldingFilter.incrementToken()`.
    fn increment_token(
        &mut self,
        source: &mut AttributeSource,
        input: &mut dyn TokenStream,
    ) -> Result<bool> {
        if let Some(state) = self.state.take() {
            debug_assert!(
                self.preserve_original,
                "state should only be captured if preserveOriginal is true"
            );
            source.restore_state(&state)?;
            self.pos_inc_attr.borrow_mut().set_position_increment(0);
            return Ok(true);
        }
        if input.increment_token()? {
            // `final char[] buffer = termAtt.buffer(); final int length =
            // termAtt.length();`: the term is read in place.
            let preserve = {
                let term_att = self.term_att.borrow();
                let length = term_att.length();
                let buffer = &term_att.buffer()[..length];

                // If no characters actually require rewriting then we
                // just return token as-is:
                if !buffer.iter().any(|&c| c >= 0x0080) {
                    return Ok(true);
                }
                Self::fold_into_output(
                    &mut self.output,
                    &mut self.output_pos,
                    self.preserve_original,
                    buffer,
                    length,
                )
            };
            // `foldToASCII(buffer, length)` captures the state of the
            // unfolded token before `termAtt.copyBuffer(output, 0,
            // outputPos)` overwrites it.
            if preserve {
                self.state = source.capture_state();
            }
            self.term_att
                .borrow_mut()
                .copy_buffer(&self.output, 0, self.output_pos);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Equivalent to `ASCIIFoldingFilter.reset()`.
    fn reset(&mut self, _source: &mut AttributeSource, input: &mut dyn TokenStream) -> Result<()> {
        input.reset()?;
        self.state = None;
        Ok(())
    }
}

/// This class converts alphabetic, numeric, and symbolic Unicode characters
/// which are not in the first 127 ASCII characters (the "Basic Latin" Unicode
/// block) into their ASCII equivalents, if one exists.
///
/// Characters from the following Unicode blocks are converted; however, only
/// those characters with reasonable ASCII alternatives are converted: C1
/// Controls and Latin-1 Supplement, Latin Extended-A, Latin Extended-B, Latin
/// Extended Additional, Latin Extended-C, Latin Extended-D, IPA Extensions,
/// Phonetic Extensions, Phonetic Extensions Supplement, General Punctuation,
/// Superscripts and Subscripts, Enclosed Alphanumerics, Dingbats,
/// Supplemental Punctuation, Alphabetic Presentation Forms, Halfwidth and
/// Fullwidth Forms. See
/// <http://en.wikipedia.org/wiki/Latin_characters_in_Unicode>.
///
/// For example, 'à' will be replaced by 'a'.
///
/// Equivalent to `org.apache.lucene.analysis.miscellaneous.ASCIIFoldingFilter`.
pub type ASCIIFoldingFilter = TokenFilter<ASCIIFoldingFilterLogic>;

/// Create a new [`ASCIIFoldingFilter`] that does not preserve the original
/// tokens.
///
/// Equivalent to `ASCIIFoldingFilter(TokenStream)`, `this(input, false)`.
///
/// # Errors
///
/// What the stream's attribute factory raises for an interface it cannot
/// implement, as Java's `addAttribute` throws.
pub fn new_ascii_folding_filter(input: Box<dyn TokenStream>) -> Result<ASCIIFoldingFilter> {
    new_ascii_folding_filter_preserving(input, false)
}

/// Create a new [`ASCIIFoldingFilter`]: `input` is the `TokenStream` to
/// consume, and `preserve_original` whether the original tokens should also
/// be emitted.
///
/// Equivalent to `ASCIIFoldingFilter(TokenStream, boolean)`, which adds the
/// `CharTermAttribute` and the `PositionIncrementAttribute`; the output buffer
/// starts with 512 characters.
///
/// # Errors
///
/// What the stream's attribute factory raises for an interface it cannot
/// implement, as Java's `addAttribute` throws.
pub fn new_ascii_folding_filter_preserving(
    input: Box<dyn TokenStream>,
    preserve_original: bool,
) -> Result<ASCIIFoldingFilter> {
    TokenFilter::with_logic(input, |source| {
        Ok(ASCIIFoldingFilterLogic {
            preserve_original,
            output: vec![0u16; 512],
            output_pos: 0,
            state: None,
            term_att: AttributeHandle::add(source)?,
            pos_inc_attr: AttributeHandle::add(source)?,
        })
    })
}

/// Converts characters above ASCII to their ASCII equivalents. For example,
/// accents are removed from accented characters.
///
/// `input` holds the characters to fold, from `input_pos`; the folding is
/// written into `output` (which should be of size >= `length * 4`) from
/// `output_pos`; `length` is the number of characters to fold. Returns the
/// length of output.
///
/// Equivalent to the static `ASCIIFoldingFilter.foldToASCII(char[], int,
/// char[], int, int)` (`@lucene.internal`), over UTF-16 units.
///
/// # Panics
///
/// Where Java throws `ArrayIndexOutOfBoundsException`: a range past the end
/// of `input` or `output`.
pub fn fold_to_ascii(
    input: &[u16],
    input_pos: usize,
    output: &mut [u16],
    output_pos: usize,
    length: usize,
) -> usize {
    let mut output_pos = output_pos;
    let end = input_pos + length;
    for &c in &input[input_pos..end] {
        // Quick test: if it's not in range then just keep current character
        if c < 0x0080 {
            output[output_pos] = c;
            output_pos += 1;
        } else {
            // BEGIN GENERATED by tools/translate/ascii_folding_filter.py
            match c {
                0x00C0 // À  [LATIN CAPITAL LETTER A WITH GRAVE]
                | 0x00C1 // Á  [LATIN CAPITAL LETTER A WITH ACUTE]
                | 0x00C2 // Â  [LATIN CAPITAL LETTER A WITH CIRCUMFLEX]
                | 0x00C3 // Ã  [LATIN CAPITAL LETTER A WITH TILDE]
                | 0x00C4 // Ä  [LATIN CAPITAL LETTER A WITH DIAERESIS]
                | 0x00C5 // Å  [LATIN CAPITAL LETTER A WITH RING ABOVE]
                | 0x0100 // Ā  [LATIN CAPITAL LETTER A WITH MACRON]
                | 0x0102 // Ă  [LATIN CAPITAL LETTER A WITH BREVE]
                | 0x0104 // Ą  [LATIN CAPITAL LETTER A WITH OGONEK]
                | 0x018F // Ə  http://en.wikipedia.org/wiki/Schwa  [LATIN CAPITAL LETTER SCHWA]
                | 0x01CD // Ǎ  [LATIN CAPITAL LETTER A WITH CARON]
                | 0x01DE // Ǟ  [LATIN CAPITAL LETTER A WITH DIAERESIS AND MACRON]
                | 0x01E0 // Ǡ  [LATIN CAPITAL LETTER A WITH DOT ABOVE AND MACRON]
                | 0x01FA // Ǻ  [LATIN CAPITAL LETTER A WITH RING ABOVE AND ACUTE]
                | 0x0200 // Ȁ  [LATIN CAPITAL LETTER A WITH DOUBLE GRAVE]
                | 0x0202 // Ȃ  [LATIN CAPITAL LETTER A WITH INVERTED BREVE]
                | 0x0226 // Ȧ  [LATIN CAPITAL LETTER A WITH DOT ABOVE]
                | 0x023A // Ⱥ  [LATIN CAPITAL LETTER A WITH STROKE]
                | 0x1D00 // ᴀ  [LATIN LETTER SMALL CAPITAL A]
                | 0x1E00 // Ḁ  [LATIN CAPITAL LETTER A WITH RING BELOW]
                | 0x1EA0 // Ạ  [LATIN CAPITAL LETTER A WITH DOT BELOW]
                | 0x1EA2 // Ả  [LATIN CAPITAL LETTER A WITH HOOK ABOVE]
                | 0x1EA4 // Ấ  [LATIN CAPITAL LETTER A WITH CIRCUMFLEX AND ACUTE]
                | 0x1EA6 // Ầ  [LATIN CAPITAL LETTER A WITH CIRCUMFLEX AND GRAVE]
                | 0x1EA8 // Ẩ  [LATIN CAPITAL LETTER A WITH CIRCUMFLEX AND HOOK ABOVE]
                | 0x1EAA // Ẫ  [LATIN CAPITAL LETTER A WITH CIRCUMFLEX AND TILDE]
                | 0x1EAC // Ậ  [LATIN CAPITAL LETTER A WITH CIRCUMFLEX AND DOT BELOW]
                | 0x1EAE // Ắ  [LATIN CAPITAL LETTER A WITH BREVE AND ACUTE]
                | 0x1EB0 // Ằ  [LATIN CAPITAL LETTER A WITH BREVE AND GRAVE]
                | 0x1EB2 // Ẳ  [LATIN CAPITAL LETTER A WITH BREVE AND HOOK ABOVE]
                | 0x1EB4 // Ẵ  [LATIN CAPITAL LETTER A WITH BREVE AND TILDE]
                | 0x1EB6 // Ặ  [LATIN CAPITAL LETTER A WITH BREVE AND DOT BELOW]
                | 0x24B6 // Ⓐ  [CIRCLED LATIN CAPITAL LETTER A]
                | 0xFF21 // Ａ  [FULLWIDTH LATIN CAPITAL LETTER A]
                => {
                    output[output_pos] = b'A' as u16;
                    output_pos += 1;
                }
                0x00E0 // à  [LATIN SMALL LETTER A WITH GRAVE]
                | 0x00E1 // á  [LATIN SMALL LETTER A WITH ACUTE]
                | 0x00E2 // â  [LATIN SMALL LETTER A WITH CIRCUMFLEX]
                | 0x00E3 // ã  [LATIN SMALL LETTER A WITH TILDE]
                | 0x00E4 // ä  [LATIN SMALL LETTER A WITH DIAERESIS]
                | 0x00E5 // å  [LATIN SMALL LETTER A WITH RING ABOVE]
                | 0x0101 // ā  [LATIN SMALL LETTER A WITH MACRON]
                | 0x0103 // ă  [LATIN SMALL LETTER A WITH BREVE]
                | 0x0105 // ą  [LATIN SMALL LETTER A WITH OGONEK]
                | 0x01CE // ǎ  [LATIN SMALL LETTER A WITH CARON]
                | 0x01DF // ǟ  [LATIN SMALL LETTER A WITH DIAERESIS AND MACRON]
                | 0x01E1 // ǡ  [LATIN SMALL LETTER A WITH DOT ABOVE AND MACRON]
                | 0x01FB // ǻ  [LATIN SMALL LETTER A WITH RING ABOVE AND ACUTE]
                | 0x0201 // ȁ  [LATIN SMALL LETTER A WITH DOUBLE GRAVE]
                | 0x0203 // ȃ  [LATIN SMALL LETTER A WITH INVERTED BREVE]
                | 0x0227 // ȧ  [LATIN SMALL LETTER A WITH DOT ABOVE]
                | 0x0250 // ɐ  [LATIN SMALL LETTER TURNED A]
                | 0x0259 // ə  [LATIN SMALL LETTER SCHWA]
                | 0x025A // ɚ  [LATIN SMALL LETTER SCHWA WITH HOOK]
                | 0x1D8F // ᶏ  [LATIN SMALL LETTER A WITH RETROFLEX HOOK]
                | 0x1D95 // ᶕ  [LATIN SMALL LETTER SCHWA WITH RETROFLEX HOOK]
                | 0x1E01 // ạ  [LATIN SMALL LETTER A WITH RING BELOW]
                | 0x1E9A // ả  [LATIN SMALL LETTER A WITH RIGHT HALF RING]
                | 0x1EA1 // ạ  [LATIN SMALL LETTER A WITH DOT BELOW]
                | 0x1EA3 // ả  [LATIN SMALL LETTER A WITH HOOK ABOVE]
                | 0x1EA5 // ấ  [LATIN SMALL LETTER A WITH CIRCUMFLEX AND ACUTE]
                | 0x1EA7 // ầ  [LATIN SMALL LETTER A WITH CIRCUMFLEX AND GRAVE]
                | 0x1EA9 // ẩ  [LATIN SMALL LETTER A WITH CIRCUMFLEX AND HOOK ABOVE]
                | 0x1EAB // ẫ  [LATIN SMALL LETTER A WITH CIRCUMFLEX AND TILDE]
                | 0x1EAD // ậ  [LATIN SMALL LETTER A WITH CIRCUMFLEX AND DOT BELOW]
                | 0x1EAF // ắ  [LATIN SMALL LETTER A WITH BREVE AND ACUTE]
                | 0x1EB1 // ằ  [LATIN SMALL LETTER A WITH BREVE AND GRAVE]
                | 0x1EB3 // ẳ  [LATIN SMALL LETTER A WITH BREVE AND HOOK ABOVE]
                | 0x1EB5 // ẵ  [LATIN SMALL LETTER A WITH BREVE AND TILDE]
                | 0x1EB7 // ặ  [LATIN SMALL LETTER A WITH BREVE AND DOT BELOW]
                | 0x2090 // ₐ  [LATIN SUBSCRIPT SMALL LETTER A]
                | 0x2094 // ₔ  [LATIN SUBSCRIPT SMALL LETTER SCHWA]
                | 0x24D0 // ⓐ  [CIRCLED LATIN SMALL LETTER A]
                | 0x2C65 // ⱥ  [LATIN SMALL LETTER A WITH STROKE]
                | 0x2C6F // Ɐ  [LATIN CAPITAL LETTER TURNED A]
                | 0xFF41 // ａ  [FULLWIDTH LATIN SMALL LETTER A]
                => {
                    output[output_pos] = b'a' as u16;
                    output_pos += 1;
                }
                0xA732 // Ꜳ  [LATIN CAPITAL LETTER AA]
                => {
                    output[output_pos] = b'A' as u16;
                    output_pos += 1;
                    output[output_pos] = b'A' as u16;
                    output_pos += 1;
                }
                0x00C6 // Æ  [LATIN CAPITAL LETTER AE]
                | 0x01E2 // Ǣ  [LATIN CAPITAL LETTER AE WITH MACRON]
                | 0x01FC // Ǽ  [LATIN CAPITAL LETTER AE WITH ACUTE]
                | 0x1D01 // ᴁ  [LATIN LETTER SMALL CAPITAL AE]
                => {
                    output[output_pos] = b'A' as u16;
                    output_pos += 1;
                    output[output_pos] = b'E' as u16;
                    output_pos += 1;
                }
                0xA734 // Ꜵ  [LATIN CAPITAL LETTER AO]
                => {
                    output[output_pos] = b'A' as u16;
                    output_pos += 1;
                    output[output_pos] = b'O' as u16;
                    output_pos += 1;
                }
                0xA736 // Ꜷ  [LATIN CAPITAL LETTER AU]
                => {
                    output[output_pos] = b'A' as u16;
                    output_pos += 1;
                    output[output_pos] = b'U' as u16;
                    output_pos += 1;
                }
                0xA738 // Ꜹ  [LATIN CAPITAL LETTER AV]
                | 0xA73A // Ꜻ  [LATIN CAPITAL LETTER AV WITH HORIZONTAL BAR]
                => {
                    output[output_pos] = b'A' as u16;
                    output_pos += 1;
                    output[output_pos] = b'V' as u16;
                    output_pos += 1;
                }
                0xA73C // Ꜽ  [LATIN CAPITAL LETTER AY]
                => {
                    output[output_pos] = b'A' as u16;
                    output_pos += 1;
                    output[output_pos] = b'Y' as u16;
                    output_pos += 1;
                }
                0x249C // ⒜  [PARENTHESIZED LATIN SMALL LETTER A]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'a' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0xA733 // ꜳ  [LATIN SMALL LETTER AA]
                => {
                    output[output_pos] = b'a' as u16;
                    output_pos += 1;
                    output[output_pos] = b'a' as u16;
                    output_pos += 1;
                }
                0x00E6 // æ  [LATIN SMALL LETTER AE]
                | 0x01E3 // ǣ  [LATIN SMALL LETTER AE WITH MACRON]
                | 0x01FD // ǽ  [LATIN SMALL LETTER AE WITH ACUTE]
                | 0x1D02 // ᴂ  [LATIN SMALL LETTER TURNED AE]
                => {
                    output[output_pos] = b'a' as u16;
                    output_pos += 1;
                    output[output_pos] = b'e' as u16;
                    output_pos += 1;
                }
                0xA735 // ꜵ  [LATIN SMALL LETTER AO]
                => {
                    output[output_pos] = b'a' as u16;
                    output_pos += 1;
                    output[output_pos] = b'o' as u16;
                    output_pos += 1;
                }
                0xA737 // ꜷ  [LATIN SMALL LETTER AU]
                => {
                    output[output_pos] = b'a' as u16;
                    output_pos += 1;
                    output[output_pos] = b'u' as u16;
                    output_pos += 1;
                }
                0xA739 // ꜹ  [LATIN SMALL LETTER AV]
                | 0xA73B // ꜻ  [LATIN SMALL LETTER AV WITH HORIZONTAL BAR]
                => {
                    output[output_pos] = b'a' as u16;
                    output_pos += 1;
                    output[output_pos] = b'v' as u16;
                    output_pos += 1;
                }
                0xA73D // ꜽ  [LATIN SMALL LETTER AY]
                => {
                    output[output_pos] = b'a' as u16;
                    output_pos += 1;
                    output[output_pos] = b'y' as u16;
                    output_pos += 1;
                }
                0x0181 // Ɓ  [LATIN CAPITAL LETTER B WITH HOOK]
                | 0x0182 // Ƃ  [LATIN CAPITAL LETTER B WITH TOPBAR]
                | 0x0243 // Ƀ  [LATIN CAPITAL LETTER B WITH STROKE]
                | 0x0299 // ʙ  [LATIN LETTER SMALL CAPITAL B]
                | 0x1D03 // ᴃ  [LATIN LETTER SMALL CAPITAL BARRED B]
                | 0x1E02 // Ḃ  [LATIN CAPITAL LETTER B WITH DOT ABOVE]
                | 0x1E04 // Ḅ  [LATIN CAPITAL LETTER B WITH DOT BELOW]
                | 0x1E06 // Ḇ  [LATIN CAPITAL LETTER B WITH LINE BELOW]
                | 0x24B7 // Ⓑ  [CIRCLED LATIN CAPITAL LETTER B]
                | 0xFF22 // Ｂ  [FULLWIDTH LATIN CAPITAL LETTER B]
                => {
                    output[output_pos] = b'B' as u16;
                    output_pos += 1;
                }
                0x0180 // ƀ  [LATIN SMALL LETTER B WITH STROKE]
                | 0x0183 // ƃ  [LATIN SMALL LETTER B WITH TOPBAR]
                | 0x0253 // ɓ  [LATIN SMALL LETTER B WITH HOOK]
                | 0x1D6C // ᵬ  [LATIN SMALL LETTER B WITH MIDDLE TILDE]
                | 0x1D80 // ᶀ  [LATIN SMALL LETTER B WITH PALATAL HOOK]
                | 0x1E03 // ḃ  [LATIN SMALL LETTER B WITH DOT ABOVE]
                | 0x1E05 // ḅ  [LATIN SMALL LETTER B WITH DOT BELOW]
                | 0x1E07 // ḇ  [LATIN SMALL LETTER B WITH LINE BELOW]
                | 0x24D1 // ⓑ  [CIRCLED LATIN SMALL LETTER B]
                | 0xFF42 // ｂ  [FULLWIDTH LATIN SMALL LETTER B]
                => {
                    output[output_pos] = b'b' as u16;
                    output_pos += 1;
                }
                0x249D // ⒝  [PARENTHESIZED LATIN SMALL LETTER B]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'b' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x00C7 // Ç  [LATIN CAPITAL LETTER C WITH CEDILLA]
                | 0x0106 // Ć  [LATIN CAPITAL LETTER C WITH ACUTE]
                | 0x0108 // Ĉ  [LATIN CAPITAL LETTER C WITH CIRCUMFLEX]
                | 0x010A // Ċ  [LATIN CAPITAL LETTER C WITH DOT ABOVE]
                | 0x010C // Č  [LATIN CAPITAL LETTER C WITH CARON]
                | 0x0187 // Ƈ  [LATIN CAPITAL LETTER C WITH HOOK]
                | 0x023B // Ȼ  [LATIN CAPITAL LETTER C WITH STROKE]
                | 0x0297 // ʗ  [LATIN LETTER STRETCHED C]
                | 0x1D04 // ᴄ  [LATIN LETTER SMALL CAPITAL C]
                | 0x1E08 // Ḉ  [LATIN CAPITAL LETTER C WITH CEDILLA AND ACUTE]
                | 0x24B8 // Ⓒ  [CIRCLED LATIN CAPITAL LETTER C]
                | 0xFF23 // Ｃ  [FULLWIDTH LATIN CAPITAL LETTER C]
                => {
                    output[output_pos] = b'C' as u16;
                    output_pos += 1;
                }
                0x00E7 // ç  [LATIN SMALL LETTER C WITH CEDILLA]
                | 0x0107 // ć  [LATIN SMALL LETTER C WITH ACUTE]
                | 0x0109 // ĉ  [LATIN SMALL LETTER C WITH CIRCUMFLEX]
                | 0x010B // ċ  [LATIN SMALL LETTER C WITH DOT ABOVE]
                | 0x010D // č  [LATIN SMALL LETTER C WITH CARON]
                | 0x0188 // ƈ  [LATIN SMALL LETTER C WITH HOOK]
                | 0x023C // ȼ  [LATIN SMALL LETTER C WITH STROKE]
                | 0x0255 // ɕ  [LATIN SMALL LETTER C WITH CURL]
                | 0x1E09 // ḉ  [LATIN SMALL LETTER C WITH CEDILLA AND ACUTE]
                | 0x2184 // ↄ  [LATIN SMALL LETTER REVERSED C]
                | 0x24D2 // ⓒ  [CIRCLED LATIN SMALL LETTER C]
                | 0xA73E // Ꜿ  [LATIN CAPITAL LETTER REVERSED C WITH DOT]
                | 0xA73F // ꜿ  [LATIN SMALL LETTER REVERSED C WITH DOT]
                | 0xFF43 // ｃ  [FULLWIDTH LATIN SMALL LETTER C]
                => {
                    output[output_pos] = b'c' as u16;
                    output_pos += 1;
                }
                0x249E // ⒞  [PARENTHESIZED LATIN SMALL LETTER C]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'c' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x00D0 // Ð  [LATIN CAPITAL LETTER ETH]
                | 0x010E // Ď  [LATIN CAPITAL LETTER D WITH CARON]
                | 0x0110 // Đ  [LATIN CAPITAL LETTER D WITH STROKE]
                | 0x0189 // Ɖ  [LATIN CAPITAL LETTER AFRICAN D]
                | 0x018A // Ɗ  [LATIN CAPITAL LETTER D WITH HOOK]
                | 0x018B // Ƌ  [LATIN CAPITAL LETTER D WITH TOPBAR]
                | 0x1D05 // ᴅ  [LATIN LETTER SMALL CAPITAL D]
                | 0x1D06 // ᴆ  [LATIN LETTER SMALL CAPITAL ETH]
                | 0x1E0A // Ḋ  [LATIN CAPITAL LETTER D WITH DOT ABOVE]
                | 0x1E0C // Ḍ  [LATIN CAPITAL LETTER D WITH DOT BELOW]
                | 0x1E0E // Ḏ  [LATIN CAPITAL LETTER D WITH LINE BELOW]
                | 0x1E10 // Ḑ  [LATIN CAPITAL LETTER D WITH CEDILLA]
                | 0x1E12 // Ḓ  [LATIN CAPITAL LETTER D WITH CIRCUMFLEX BELOW]
                | 0x24B9 // Ⓓ  [CIRCLED LATIN CAPITAL LETTER D]
                | 0xA779 // Ꝺ  [LATIN CAPITAL LETTER INSULAR D]
                | 0xFF24 // Ｄ  [FULLWIDTH LATIN CAPITAL LETTER D]
                => {
                    output[output_pos] = b'D' as u16;
                    output_pos += 1;
                }
                0x00F0 // ð  [LATIN SMALL LETTER ETH]
                | 0x010F // ď  [LATIN SMALL LETTER D WITH CARON]
                | 0x0111 // đ  [LATIN SMALL LETTER D WITH STROKE]
                | 0x018C // ƌ  [LATIN SMALL LETTER D WITH TOPBAR]
                | 0x0221 // ȡ  [LATIN SMALL LETTER D WITH CURL]
                | 0x0256 // ɖ  [LATIN SMALL LETTER D WITH TAIL]
                | 0x0257 // ɗ  [LATIN SMALL LETTER D WITH HOOK]
                | 0x1D6D // ᵭ  [LATIN SMALL LETTER D WITH MIDDLE TILDE]
                | 0x1D81 // ᶁ  [LATIN SMALL LETTER D WITH PALATAL HOOK]
                | 0x1D91 // ᶑ  [LATIN SMALL LETTER D WITH HOOK AND TAIL]
                | 0x1E0B // ḋ  [LATIN SMALL LETTER D WITH DOT ABOVE]
                | 0x1E0D // ḍ  [LATIN SMALL LETTER D WITH DOT BELOW]
                | 0x1E0F // ḏ  [LATIN SMALL LETTER D WITH LINE BELOW]
                | 0x1E11 // ḑ  [LATIN SMALL LETTER D WITH CEDILLA]
                | 0x1E13 // ḓ  [LATIN SMALL LETTER D WITH CIRCUMFLEX BELOW]
                | 0x24D3 // ⓓ  [CIRCLED LATIN SMALL LETTER D]
                | 0xA77A // ꝺ  [LATIN SMALL LETTER INSULAR D]
                | 0xFF44 // ｄ  [FULLWIDTH LATIN SMALL LETTER D]
                => {
                    output[output_pos] = b'd' as u16;
                    output_pos += 1;
                }
                0x01C4 // Ǆ  [LATIN CAPITAL LETTER DZ WITH CARON]
                | 0x01F1 // Ǳ  [LATIN CAPITAL LETTER DZ]
                => {
                    output[output_pos] = b'D' as u16;
                    output_pos += 1;
                    output[output_pos] = b'Z' as u16;
                    output_pos += 1;
                }
                0x01C5 // ǅ  [LATIN CAPITAL LETTER D WITH SMALL LETTER Z WITH CARON]
                | 0x01F2 // ǲ  [LATIN CAPITAL LETTER D WITH SMALL LETTER Z]
                => {
                    output[output_pos] = b'D' as u16;
                    output_pos += 1;
                    output[output_pos] = b'z' as u16;
                    output_pos += 1;
                }
                0x249F // ⒟  [PARENTHESIZED LATIN SMALL LETTER D]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'd' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x0238 // ȸ  [LATIN SMALL LETTER DB DIGRAPH]
                => {
                    output[output_pos] = b'd' as u16;
                    output_pos += 1;
                    output[output_pos] = b'b' as u16;
                    output_pos += 1;
                }
                0x01C6 // ǆ  [LATIN SMALL LETTER DZ WITH CARON]
                | 0x01F3 // ǳ  [LATIN SMALL LETTER DZ]
                | 0x02A3 // ʣ  [LATIN SMALL LETTER DZ DIGRAPH]
                | 0x02A5 // ʥ  [LATIN SMALL LETTER DZ DIGRAPH WITH CURL]
                => {
                    output[output_pos] = b'd' as u16;
                    output_pos += 1;
                    output[output_pos] = b'z' as u16;
                    output_pos += 1;
                }
                0x00C8 // È  [LATIN CAPITAL LETTER E WITH GRAVE]
                | 0x00C9 // É  [LATIN CAPITAL LETTER E WITH ACUTE]
                | 0x00CA // Ê  [LATIN CAPITAL LETTER E WITH CIRCUMFLEX]
                | 0x00CB // Ë  [LATIN CAPITAL LETTER E WITH DIAERESIS]
                | 0x0112 // Ē  [LATIN CAPITAL LETTER E WITH MACRON]
                | 0x0114 // Ĕ  [LATIN CAPITAL LETTER E WITH BREVE]
                | 0x0116 // Ė  [LATIN CAPITAL LETTER E WITH DOT ABOVE]
                | 0x0118 // Ę  [LATIN CAPITAL LETTER E WITH OGONEK]
                | 0x011A // Ě  [LATIN CAPITAL LETTER E WITH CARON]
                | 0x018E // Ǝ  [LATIN CAPITAL LETTER REVERSED E]
                | 0x0190 // Ɛ  [LATIN CAPITAL LETTER OPEN E]
                | 0x0204 // Ȅ  [LATIN CAPITAL LETTER E WITH DOUBLE GRAVE]
                | 0x0206 // Ȇ  [LATIN CAPITAL LETTER E WITH INVERTED BREVE]
                | 0x0228 // Ȩ  [LATIN CAPITAL LETTER E WITH CEDILLA]
                | 0x0246 // Ɇ  [LATIN CAPITAL LETTER E WITH STROKE]
                | 0x1D07 // ᴇ  [LATIN LETTER SMALL CAPITAL E]
                | 0x1E14 // Ḕ  [LATIN CAPITAL LETTER E WITH MACRON AND GRAVE]
                | 0x1E16 // Ḗ  [LATIN CAPITAL LETTER E WITH MACRON AND ACUTE]
                | 0x1E18 // Ḙ  [LATIN CAPITAL LETTER E WITH CIRCUMFLEX BELOW]
                | 0x1E1A // Ḛ  [LATIN CAPITAL LETTER E WITH TILDE BELOW]
                | 0x1E1C // Ḝ  [LATIN CAPITAL LETTER E WITH CEDILLA AND BREVE]
                | 0x1EB8 // Ẹ  [LATIN CAPITAL LETTER E WITH DOT BELOW]
                | 0x1EBA // Ẻ  [LATIN CAPITAL LETTER E WITH HOOK ABOVE]
                | 0x1EBC // Ẽ  [LATIN CAPITAL LETTER E WITH TILDE]
                | 0x1EBE // Ế  [LATIN CAPITAL LETTER E WITH CIRCUMFLEX AND ACUTE]
                | 0x1EC0 // Ề  [LATIN CAPITAL LETTER E WITH CIRCUMFLEX AND GRAVE]
                | 0x1EC2 // Ể  [LATIN CAPITAL LETTER E WITH CIRCUMFLEX AND HOOK ABOVE]
                | 0x1EC4 // Ễ  [LATIN CAPITAL LETTER E WITH CIRCUMFLEX AND TILDE]
                | 0x1EC6 // Ệ  [LATIN CAPITAL LETTER E WITH CIRCUMFLEX AND DOT BELOW]
                | 0x24BA // Ⓔ  [CIRCLED LATIN CAPITAL LETTER E]
                | 0x2C7B // ⱻ  [LATIN LETTER SMALL CAPITAL TURNED E]
                | 0xFF25 // Ｅ  [FULLWIDTH LATIN CAPITAL LETTER E]
                => {
                    output[output_pos] = b'E' as u16;
                    output_pos += 1;
                }
                0x00E8 // è  [LATIN SMALL LETTER E WITH GRAVE]
                | 0x00E9 // é  [LATIN SMALL LETTER E WITH ACUTE]
                | 0x00EA // ê  [LATIN SMALL LETTER E WITH CIRCUMFLEX]
                | 0x00EB // ë  [LATIN SMALL LETTER E WITH DIAERESIS]
                | 0x0113 // ē  [LATIN SMALL LETTER E WITH MACRON]
                | 0x0115 // ĕ  [LATIN SMALL LETTER E WITH BREVE]
                | 0x0117 // ė  [LATIN SMALL LETTER E WITH DOT ABOVE]
                | 0x0119 // ę  [LATIN SMALL LETTER E WITH OGONEK]
                | 0x011B // ě  [LATIN SMALL LETTER E WITH CARON]
                | 0x01DD // ǝ  [LATIN SMALL LETTER TURNED E]
                | 0x0205 // ȅ  [LATIN SMALL LETTER E WITH DOUBLE GRAVE]
                | 0x0207 // ȇ  [LATIN SMALL LETTER E WITH INVERTED BREVE]
                | 0x0229 // ȩ  [LATIN SMALL LETTER E WITH CEDILLA]
                | 0x0247 // ɇ  [LATIN SMALL LETTER E WITH STROKE]
                | 0x0258 // ɘ  [LATIN SMALL LETTER REVERSED E]
                | 0x025B // ɛ  [LATIN SMALL LETTER OPEN E]
                | 0x025C // ɜ  [LATIN SMALL LETTER REVERSED OPEN E]
                | 0x025D // ɝ  [LATIN SMALL LETTER REVERSED OPEN E WITH HOOK]
                | 0x025E // ɞ  [LATIN SMALL LETTER CLOSED REVERSED OPEN E]
                | 0x029A // ʚ  [LATIN SMALL LETTER CLOSED OPEN E]
                | 0x1D08 // ᴈ  [LATIN SMALL LETTER TURNED OPEN E]
                | 0x1D92 // ᶒ  [LATIN SMALL LETTER E WITH RETROFLEX HOOK]
                | 0x1D93 // ᶓ  [LATIN SMALL LETTER OPEN E WITH RETROFLEX HOOK]
                | 0x1D94 // ᶔ  [LATIN SMALL LETTER REVERSED OPEN E WITH RETROFLEX HOOK]
                | 0x1E15 // ḕ  [LATIN SMALL LETTER E WITH MACRON AND GRAVE]
                | 0x1E17 // ḗ  [LATIN SMALL LETTER E WITH MACRON AND ACUTE]
                | 0x1E19 // ḙ  [LATIN SMALL LETTER E WITH CIRCUMFLEX BELOW]
                | 0x1E1B // ḛ  [LATIN SMALL LETTER E WITH TILDE BELOW]
                | 0x1E1D // ḝ  [LATIN SMALL LETTER E WITH CEDILLA AND BREVE]
                | 0x1EB9 // ẹ  [LATIN SMALL LETTER E WITH DOT BELOW]
                | 0x1EBB // ẻ  [LATIN SMALL LETTER E WITH HOOK ABOVE]
                | 0x1EBD // ẽ  [LATIN SMALL LETTER E WITH TILDE]
                | 0x1EBF // ế  [LATIN SMALL LETTER E WITH CIRCUMFLEX AND ACUTE]
                | 0x1EC1 // ề  [LATIN SMALL LETTER E WITH CIRCUMFLEX AND GRAVE]
                | 0x1EC3 // ể  [LATIN SMALL LETTER E WITH CIRCUMFLEX AND HOOK ABOVE]
                | 0x1EC5 // ễ  [LATIN SMALL LETTER E WITH CIRCUMFLEX AND TILDE]
                | 0x1EC7 // ệ  [LATIN SMALL LETTER E WITH CIRCUMFLEX AND DOT BELOW]
                | 0x2091 // ₑ  [LATIN SUBSCRIPT SMALL LETTER E]
                | 0x24D4 // ⓔ  [CIRCLED LATIN SMALL LETTER E]
                | 0x2C78 // ⱸ  [LATIN SMALL LETTER E WITH NOTCH]
                | 0xFF45 // ｅ  [FULLWIDTH LATIN SMALL LETTER E]
                => {
                    output[output_pos] = b'e' as u16;
                    output_pos += 1;
                }
                0x24A0 // ⒠  [PARENTHESIZED LATIN SMALL LETTER E]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'e' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x0191 // Ƒ  [LATIN CAPITAL LETTER F WITH HOOK]
                | 0x1E1E // Ḟ  [LATIN CAPITAL LETTER F WITH DOT ABOVE]
                | 0x24BB // Ⓕ  [CIRCLED LATIN CAPITAL LETTER F]
                | 0xA730 // ꜰ  [LATIN LETTER SMALL CAPITAL F]
                | 0xA77B // Ꝼ  [LATIN CAPITAL LETTER INSULAR F]
                | 0xA7FB // ꟻ  [LATIN EPIGRAPHIC LETTER REVERSED F]
                | 0xFF26 // Ｆ  [FULLWIDTH LATIN CAPITAL LETTER F]
                => {
                    output[output_pos] = b'F' as u16;
                    output_pos += 1;
                }
                0x0192 // ƒ  [LATIN SMALL LETTER F WITH HOOK]
                | 0x1D6E // ᵮ  [LATIN SMALL LETTER F WITH MIDDLE TILDE]
                | 0x1D82 // ᶂ  [LATIN SMALL LETTER F WITH PALATAL HOOK]
                | 0x1E1F // ḟ  [LATIN SMALL LETTER F WITH DOT ABOVE]
                | 0x1E9B // ẛ  [LATIN SMALL LETTER LONG S WITH DOT ABOVE]
                | 0x24D5 // ⓕ  [CIRCLED LATIN SMALL LETTER F]
                | 0xA77C // ꝼ  [LATIN SMALL LETTER INSULAR F]
                | 0xFF46 // ｆ  [FULLWIDTH LATIN SMALL LETTER F]
                => {
                    output[output_pos] = b'f' as u16;
                    output_pos += 1;
                }
                0x24A1 // ⒡  [PARENTHESIZED LATIN SMALL LETTER F]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'f' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0xFB00 // ﬀ  [LATIN SMALL LIGATURE FF]
                => {
                    output[output_pos] = b'f' as u16;
                    output_pos += 1;
                    output[output_pos] = b'f' as u16;
                    output_pos += 1;
                }
                0xFB03 // ﬃ  [LATIN SMALL LIGATURE FFI]
                => {
                    output[output_pos] = b'f' as u16;
                    output_pos += 1;
                    output[output_pos] = b'f' as u16;
                    output_pos += 1;
                    output[output_pos] = b'i' as u16;
                    output_pos += 1;
                }
                0xFB04 // ﬄ  [LATIN SMALL LIGATURE FFL]
                => {
                    output[output_pos] = b'f' as u16;
                    output_pos += 1;
                    output[output_pos] = b'f' as u16;
                    output_pos += 1;
                    output[output_pos] = b'l' as u16;
                    output_pos += 1;
                }
                0xFB01 // ﬁ  [LATIN SMALL LIGATURE FI]
                => {
                    output[output_pos] = b'f' as u16;
                    output_pos += 1;
                    output[output_pos] = b'i' as u16;
                    output_pos += 1;
                }
                0xFB02 // ﬂ  [LATIN SMALL LIGATURE FL]
                => {
                    output[output_pos] = b'f' as u16;
                    output_pos += 1;
                    output[output_pos] = b'l' as u16;
                    output_pos += 1;
                }
                0x011C // Ĝ  [LATIN CAPITAL LETTER G WITH CIRCUMFLEX]
                | 0x011E // Ğ  [LATIN CAPITAL LETTER G WITH BREVE]
                | 0x0120 // Ġ  [LATIN CAPITAL LETTER G WITH DOT ABOVE]
                | 0x0122 // Ģ  [LATIN CAPITAL LETTER G WITH CEDILLA]
                | 0x0193 // Ɠ  [LATIN CAPITAL LETTER G WITH HOOK]
                | 0x01E4 // Ǥ  [LATIN CAPITAL LETTER G WITH STROKE]
                | 0x01E5 // ǥ  [LATIN SMALL LETTER G WITH STROKE]
                | 0x01E6 // Ǧ  [LATIN CAPITAL LETTER G WITH CARON]
                | 0x01E7 // ǧ  [LATIN SMALL LETTER G WITH CARON]
                | 0x01F4 // Ǵ  [LATIN CAPITAL LETTER G WITH ACUTE]
                | 0x0262 // ɢ  [LATIN LETTER SMALL CAPITAL G]
                | 0x029B // ʛ  [LATIN LETTER SMALL CAPITAL G WITH HOOK]
                | 0x1E20 // Ḡ  [LATIN CAPITAL LETTER G WITH MACRON]
                | 0x24BC // Ⓖ  [CIRCLED LATIN CAPITAL LETTER G]
                | 0xA77D // Ᵹ  [LATIN CAPITAL LETTER INSULAR G]
                | 0xA77E // Ꝿ  [LATIN CAPITAL LETTER TURNED INSULAR G]
                | 0xFF27 // Ｇ  [FULLWIDTH LATIN CAPITAL LETTER G]
                => {
                    output[output_pos] = b'G' as u16;
                    output_pos += 1;
                }
                0x011D // ĝ  [LATIN SMALL LETTER G WITH CIRCUMFLEX]
                | 0x011F // ğ  [LATIN SMALL LETTER G WITH BREVE]
                | 0x0121 // ġ  [LATIN SMALL LETTER G WITH DOT ABOVE]
                | 0x0123 // ģ  [LATIN SMALL LETTER G WITH CEDILLA]
                | 0x01F5 // ǵ  [LATIN SMALL LETTER G WITH ACUTE]
                | 0x0260 // ɠ  [LATIN SMALL LETTER G WITH HOOK]
                | 0x0261 // ɡ  [LATIN SMALL LETTER SCRIPT G]
                | 0x1D77 // ᵷ  [LATIN SMALL LETTER TURNED G]
                | 0x1D79 // ᵹ  [LATIN SMALL LETTER INSULAR G]
                | 0x1D83 // ᶃ  [LATIN SMALL LETTER G WITH PALATAL HOOK]
                | 0x1E21 // ḡ  [LATIN SMALL LETTER G WITH MACRON]
                | 0x24D6 // ⓖ  [CIRCLED LATIN SMALL LETTER G]
                | 0xA77F // ꝿ  [LATIN SMALL LETTER TURNED INSULAR G]
                | 0xFF47 // ｇ  [FULLWIDTH LATIN SMALL LETTER G]
                => {
                    output[output_pos] = b'g' as u16;
                    output_pos += 1;
                }
                0x24A2 // ⒢  [PARENTHESIZED LATIN SMALL LETTER G]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'g' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x0124 // Ĥ  [LATIN CAPITAL LETTER H WITH CIRCUMFLEX]
                | 0x0126 // Ħ  [LATIN CAPITAL LETTER H WITH STROKE]
                | 0x021E // Ȟ  [LATIN CAPITAL LETTER H WITH CARON]
                | 0x029C // ʜ  [LATIN LETTER SMALL CAPITAL H]
                | 0x1E22 // Ḣ  [LATIN CAPITAL LETTER H WITH DOT ABOVE]
                | 0x1E24 // Ḥ  [LATIN CAPITAL LETTER H WITH DOT BELOW]
                | 0x1E26 // Ḧ  [LATIN CAPITAL LETTER H WITH DIAERESIS]
                | 0x1E28 // Ḩ  [LATIN CAPITAL LETTER H WITH CEDILLA]
                | 0x1E2A // Ḫ  [LATIN CAPITAL LETTER H WITH BREVE BELOW]
                | 0x24BD // Ⓗ  [CIRCLED LATIN CAPITAL LETTER H]
                | 0x2C67 // Ⱨ  [LATIN CAPITAL LETTER H WITH DESCENDER]
                | 0x2C75 // Ⱶ  [LATIN CAPITAL LETTER HALF H]
                | 0xFF28 // Ｈ  [FULLWIDTH LATIN CAPITAL LETTER H]
                => {
                    output[output_pos] = b'H' as u16;
                    output_pos += 1;
                }
                0x0125 // ĥ  [LATIN SMALL LETTER H WITH CIRCUMFLEX]
                | 0x0127 // ħ  [LATIN SMALL LETTER H WITH STROKE]
                | 0x021F // ȟ  [LATIN SMALL LETTER H WITH CARON]
                | 0x0265 // ɥ  [LATIN SMALL LETTER TURNED H]
                | 0x0266 // ɦ  [LATIN SMALL LETTER H WITH HOOK]
                | 0x02AE // ʮ  [LATIN SMALL LETTER TURNED H WITH FISHHOOK]
                | 0x02AF // ʯ  [LATIN SMALL LETTER TURNED H WITH FISHHOOK AND TAIL]
                | 0x1E23 // ḣ  [LATIN SMALL LETTER H WITH DOT ABOVE]
                | 0x1E25 // ḥ  [LATIN SMALL LETTER H WITH DOT BELOW]
                | 0x1E27 // ḧ  [LATIN SMALL LETTER H WITH DIAERESIS]
                | 0x1E29 // ḩ  [LATIN SMALL LETTER H WITH CEDILLA]
                | 0x1E2B // ḫ  [LATIN SMALL LETTER H WITH BREVE BELOW]
                | 0x1E96 // ẖ  [LATIN SMALL LETTER H WITH LINE BELOW]
                | 0x24D7 // ⓗ  [CIRCLED LATIN SMALL LETTER H]
                | 0x2C68 // ⱨ  [LATIN SMALL LETTER H WITH DESCENDER]
                | 0x2C76 // ⱶ  [LATIN SMALL LETTER HALF H]
                | 0xFF48 // ｈ  [FULLWIDTH LATIN SMALL LETTER H]
                => {
                    output[output_pos] = b'h' as u16;
                    output_pos += 1;
                }
                0x01F6 // Ƕ  http://en.wikipedia.org/wiki/Hwair  [LATIN CAPITAL LETTER HWAIR]
                => {
                    output[output_pos] = b'H' as u16;
                    output_pos += 1;
                    output[output_pos] = b'V' as u16;
                    output_pos += 1;
                }
                0x24A3 // ⒣  [PARENTHESIZED LATIN SMALL LETTER H]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'h' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x0195 // ƕ  [LATIN SMALL LETTER HV]
                => {
                    output[output_pos] = b'h' as u16;
                    output_pos += 1;
                    output[output_pos] = b'v' as u16;
                    output_pos += 1;
                }
                0x00CC // Ì  [LATIN CAPITAL LETTER I WITH GRAVE]
                | 0x00CD // Í  [LATIN CAPITAL LETTER I WITH ACUTE]
                | 0x00CE // Î  [LATIN CAPITAL LETTER I WITH CIRCUMFLEX]
                | 0x00CF // Ï  [LATIN CAPITAL LETTER I WITH DIAERESIS]
                | 0x0128 // Ĩ  [LATIN CAPITAL LETTER I WITH TILDE]
                | 0x012A // Ī  [LATIN CAPITAL LETTER I WITH MACRON]
                | 0x012C // Ĭ  [LATIN CAPITAL LETTER I WITH BREVE]
                | 0x012E // Į  [LATIN CAPITAL LETTER I WITH OGONEK]
                | 0x0130 // İ  [LATIN CAPITAL LETTER I WITH DOT ABOVE]
                | 0x0196 // Ɩ  [LATIN CAPITAL LETTER IOTA]
                | 0x0197 // Ɨ  [LATIN CAPITAL LETTER I WITH STROKE]
                | 0x01CF // Ǐ  [LATIN CAPITAL LETTER I WITH CARON]
                | 0x0208 // Ȉ  [LATIN CAPITAL LETTER I WITH DOUBLE GRAVE]
                | 0x020A // Ȋ  [LATIN CAPITAL LETTER I WITH INVERTED BREVE]
                | 0x026A // ɪ  [LATIN LETTER SMALL CAPITAL I]
                | 0x1D7B // ᵻ  [LATIN SMALL CAPITAL LETTER I WITH STROKE]
                | 0x1E2C // Ḭ  [LATIN CAPITAL LETTER I WITH TILDE BELOW]
                | 0x1E2E // Ḯ  [LATIN CAPITAL LETTER I WITH DIAERESIS AND ACUTE]
                | 0x1EC8 // Ỉ  [LATIN CAPITAL LETTER I WITH HOOK ABOVE]
                | 0x1ECA // Ị  [LATIN CAPITAL LETTER I WITH DOT BELOW]
                | 0x24BE // Ⓘ  [CIRCLED LATIN CAPITAL LETTER I]
                | 0xA7FE // ꟾ  [LATIN EPIGRAPHIC LETTER I LONGA]
                | 0xFF29 // Ｉ  [FULLWIDTH LATIN CAPITAL LETTER I]
                => {
                    output[output_pos] = b'I' as u16;
                    output_pos += 1;
                }
                0x00EC // ì  [LATIN SMALL LETTER I WITH GRAVE]
                | 0x00ED // í  [LATIN SMALL LETTER I WITH ACUTE]
                | 0x00EE // î  [LATIN SMALL LETTER I WITH CIRCUMFLEX]
                | 0x00EF // ï  [LATIN SMALL LETTER I WITH DIAERESIS]
                | 0x0129 // ĩ  [LATIN SMALL LETTER I WITH TILDE]
                | 0x012B // ī  [LATIN SMALL LETTER I WITH MACRON]
                | 0x012D // ĭ  [LATIN SMALL LETTER I WITH BREVE]
                | 0x012F // į  [LATIN SMALL LETTER I WITH OGONEK]
                | 0x0131 // ı  [LATIN SMALL LETTER DOTLESS I]
                | 0x01D0 // ǐ  [LATIN SMALL LETTER I WITH CARON]
                | 0x0209 // ȉ  [LATIN SMALL LETTER I WITH DOUBLE GRAVE]
                | 0x020B // ȋ  [LATIN SMALL LETTER I WITH INVERTED BREVE]
                | 0x0268 // ɨ  [LATIN SMALL LETTER I WITH STROKE]
                | 0x1D09 // ᴉ  [LATIN SMALL LETTER TURNED I]
                | 0x1D62 // ᵢ  [LATIN SUBSCRIPT SMALL LETTER I]
                | 0x1D7C // ᵼ  [LATIN SMALL LETTER IOTA WITH STROKE]
                | 0x1D96 // ᶖ  [LATIN SMALL LETTER I WITH RETROFLEX HOOK]
                | 0x1E2D // ḭ  [LATIN SMALL LETTER I WITH TILDE BELOW]
                | 0x1E2F // ḯ  [LATIN SMALL LETTER I WITH DIAERESIS AND ACUTE]
                | 0x1EC9 // ỉ  [LATIN SMALL LETTER I WITH HOOK ABOVE]
                | 0x1ECB // ị  [LATIN SMALL LETTER I WITH DOT BELOW]
                | 0x2071 // ⁱ  [SUPERSCRIPT LATIN SMALL LETTER I]
                | 0x24D8 // ⓘ  [CIRCLED LATIN SMALL LETTER I]
                | 0xFF49 // ｉ  [FULLWIDTH LATIN SMALL LETTER I]
                => {
                    output[output_pos] = b'i' as u16;
                    output_pos += 1;
                }
                0x0132 // Ĳ  [LATIN CAPITAL LIGATURE IJ]
                => {
                    output[output_pos] = b'I' as u16;
                    output_pos += 1;
                    output[output_pos] = b'J' as u16;
                    output_pos += 1;
                }
                0x24A4 // ⒤  [PARENTHESIZED LATIN SMALL LETTER I]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'i' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x0133 // ĳ  [LATIN SMALL LIGATURE IJ]
                => {
                    output[output_pos] = b'i' as u16;
                    output_pos += 1;
                    output[output_pos] = b'j' as u16;
                    output_pos += 1;
                }
                0x0134 // Ĵ  [LATIN CAPITAL LETTER J WITH CIRCUMFLEX]
                | 0x0248 // Ɉ  [LATIN CAPITAL LETTER J WITH STROKE]
                | 0x1D0A // ᴊ  [LATIN LETTER SMALL CAPITAL J]
                | 0x24BF // Ⓙ  [CIRCLED LATIN CAPITAL LETTER J]
                | 0xFF2A // Ｊ  [FULLWIDTH LATIN CAPITAL LETTER J]
                => {
                    output[output_pos] = b'J' as u16;
                    output_pos += 1;
                }
                0x0135 // ĵ  [LATIN SMALL LETTER J WITH CIRCUMFLEX]
                | 0x01F0 // ǰ  [LATIN SMALL LETTER J WITH CARON]
                | 0x0237 // ȷ  [LATIN SMALL LETTER DOTLESS J]
                | 0x0249 // ɉ  [LATIN SMALL LETTER J WITH STROKE]
                | 0x025F // ɟ  [LATIN SMALL LETTER DOTLESS J WITH STROKE]
                | 0x0284 // ʄ  [LATIN SMALL LETTER DOTLESS J WITH STROKE AND HOOK]
                | 0x029D // ʝ  [LATIN SMALL LETTER J WITH CROSSED-TAIL]
                | 0x24D9 // ⓙ  [CIRCLED LATIN SMALL LETTER J]
                | 0x2C7C // ⱼ  [LATIN SUBSCRIPT SMALL LETTER J]
                | 0xFF4A // ｊ  [FULLWIDTH LATIN SMALL LETTER J]
                => {
                    output[output_pos] = b'j' as u16;
                    output_pos += 1;
                }
                0x24A5 // ⒥  [PARENTHESIZED LATIN SMALL LETTER J]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'j' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x0136 // Ķ  [LATIN CAPITAL LETTER K WITH CEDILLA]
                | 0x0198 // Ƙ  [LATIN CAPITAL LETTER K WITH HOOK]
                | 0x01E8 // Ǩ  [LATIN CAPITAL LETTER K WITH CARON]
                | 0x1D0B // ᴋ  [LATIN LETTER SMALL CAPITAL K]
                | 0x1E30 // Ḱ  [LATIN CAPITAL LETTER K WITH ACUTE]
                | 0x1E32 // Ḳ  [LATIN CAPITAL LETTER K WITH DOT BELOW]
                | 0x1E34 // Ḵ  [LATIN CAPITAL LETTER K WITH LINE BELOW]
                | 0x24C0 // Ⓚ  [CIRCLED LATIN CAPITAL LETTER K]
                | 0x2C69 // Ⱪ  [LATIN CAPITAL LETTER K WITH DESCENDER]
                | 0xA740 // Ꝁ  [LATIN CAPITAL LETTER K WITH STROKE]
                | 0xA742 // Ꝃ  [LATIN CAPITAL LETTER K WITH DIAGONAL STROKE]
                | 0xA744 // Ꝅ  [LATIN CAPITAL LETTER K WITH STROKE AND DIAGONAL STROKE]
                | 0xFF2B // Ｋ  [FULLWIDTH LATIN CAPITAL LETTER K]
                => {
                    output[output_pos] = b'K' as u16;
                    output_pos += 1;
                }
                0x0137 // ķ  [LATIN SMALL LETTER K WITH CEDILLA]
                | 0x0199 // ƙ  [LATIN SMALL LETTER K WITH HOOK]
                | 0x01E9 // ǩ  [LATIN SMALL LETTER K WITH CARON]
                | 0x029E // ʞ  [LATIN SMALL LETTER TURNED K]
                | 0x1D84 // ᶄ  [LATIN SMALL LETTER K WITH PALATAL HOOK]
                | 0x1E31 // ḱ  [LATIN SMALL LETTER K WITH ACUTE]
                | 0x1E33 // ḳ  [LATIN SMALL LETTER K WITH DOT BELOW]
                | 0x1E35 // ḵ  [LATIN SMALL LETTER K WITH LINE BELOW]
                | 0x24DA // ⓚ  [CIRCLED LATIN SMALL LETTER K]
                | 0x2C6A // ⱪ  [LATIN SMALL LETTER K WITH DESCENDER]
                | 0xA741 // ꝁ  [LATIN SMALL LETTER K WITH STROKE]
                | 0xA743 // ꝃ  [LATIN SMALL LETTER K WITH DIAGONAL STROKE]
                | 0xA745 // ꝅ  [LATIN SMALL LETTER K WITH STROKE AND DIAGONAL STROKE]
                | 0xFF4B // ｋ  [FULLWIDTH LATIN SMALL LETTER K]
                => {
                    output[output_pos] = b'k' as u16;
                    output_pos += 1;
                }
                0x24A6 // ⒦  [PARENTHESIZED LATIN SMALL LETTER K]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'k' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x0139 // Ĺ  [LATIN CAPITAL LETTER L WITH ACUTE]
                | 0x013B // Ļ  [LATIN CAPITAL LETTER L WITH CEDILLA]
                | 0x013D // Ľ  [LATIN CAPITAL LETTER L WITH CARON]
                | 0x013F // Ŀ  [LATIN CAPITAL LETTER L WITH MIDDLE DOT]
                | 0x0141 // Ł  [LATIN CAPITAL LETTER L WITH STROKE]
                | 0x023D // Ƚ  [LATIN CAPITAL LETTER L WITH BAR]
                | 0x029F // ʟ  [LATIN LETTER SMALL CAPITAL L]
                | 0x1D0C // ᴌ  [LATIN LETTER SMALL CAPITAL L WITH STROKE]
                | 0x1E36 // Ḷ  [LATIN CAPITAL LETTER L WITH DOT BELOW]
                | 0x1E38 // Ḹ  [LATIN CAPITAL LETTER L WITH DOT BELOW AND MACRON]
                | 0x1E3A // Ḻ  [LATIN CAPITAL LETTER L WITH LINE BELOW]
                | 0x1E3C // Ḽ  [LATIN CAPITAL LETTER L WITH CIRCUMFLEX BELOW]
                | 0x24C1 // Ⓛ  [CIRCLED LATIN CAPITAL LETTER L]
                | 0x2C60 // Ⱡ  [LATIN CAPITAL LETTER L WITH DOUBLE BAR]
                | 0x2C62 // Ɫ  [LATIN CAPITAL LETTER L WITH MIDDLE TILDE]
                | 0xA746 // Ꝇ  [LATIN CAPITAL LETTER BROKEN L]
                | 0xA748 // Ꝉ  [LATIN CAPITAL LETTER L WITH HIGH STROKE]
                | 0xA780 // Ꞁ  [LATIN CAPITAL LETTER TURNED L]
                | 0xFF2C // Ｌ  [FULLWIDTH LATIN CAPITAL LETTER L]
                => {
                    output[output_pos] = b'L' as u16;
                    output_pos += 1;
                }
                0x013A // ĺ  [LATIN SMALL LETTER L WITH ACUTE]
                | 0x013C // ļ  [LATIN SMALL LETTER L WITH CEDILLA]
                | 0x013E // ľ  [LATIN SMALL LETTER L WITH CARON]
                | 0x0140 // ŀ  [LATIN SMALL LETTER L WITH MIDDLE DOT]
                | 0x0142 // ł  [LATIN SMALL LETTER L WITH STROKE]
                | 0x019A // ƚ  [LATIN SMALL LETTER L WITH BAR]
                | 0x0234 // ȴ  [LATIN SMALL LETTER L WITH CURL]
                | 0x026B // ɫ  [LATIN SMALL LETTER L WITH MIDDLE TILDE]
                | 0x026C // ɬ  [LATIN SMALL LETTER L WITH BELT]
                | 0x026D // ɭ  [LATIN SMALL LETTER L WITH RETROFLEX HOOK]
                | 0x1D85 // ᶅ  [LATIN SMALL LETTER L WITH PALATAL HOOK]
                | 0x1E37 // ḷ  [LATIN SMALL LETTER L WITH DOT BELOW]
                | 0x1E39 // ḹ  [LATIN SMALL LETTER L WITH DOT BELOW AND MACRON]
                | 0x1E3B // ḻ  [LATIN SMALL LETTER L WITH LINE BELOW]
                | 0x1E3D // ḽ  [LATIN SMALL LETTER L WITH CIRCUMFLEX BELOW]
                | 0x24DB // ⓛ  [CIRCLED LATIN SMALL LETTER L]
                | 0x2C61 // ⱡ  [LATIN SMALL LETTER L WITH DOUBLE BAR]
                | 0xA747 // ꝇ  [LATIN SMALL LETTER BROKEN L]
                | 0xA749 // ꝉ  [LATIN SMALL LETTER L WITH HIGH STROKE]
                | 0xA781 // ꞁ  [LATIN SMALL LETTER TURNED L]
                | 0xFF4C // ｌ  [FULLWIDTH LATIN SMALL LETTER L]
                => {
                    output[output_pos] = b'l' as u16;
                    output_pos += 1;
                }
                0x01C7 // Ǉ  [LATIN CAPITAL LETTER LJ]
                => {
                    output[output_pos] = b'L' as u16;
                    output_pos += 1;
                    output[output_pos] = b'J' as u16;
                    output_pos += 1;
                }
                0x1EFA // Ỻ  [LATIN CAPITAL LETTER MIDDLE-WELSH LL]
                => {
                    output[output_pos] = b'L' as u16;
                    output_pos += 1;
                    output[output_pos] = b'L' as u16;
                    output_pos += 1;
                }
                0x01C8 // ǈ  [LATIN CAPITAL LETTER L WITH SMALL LETTER J]
                => {
                    output[output_pos] = b'L' as u16;
                    output_pos += 1;
                    output[output_pos] = b'j' as u16;
                    output_pos += 1;
                }
                0x24A7 // ⒧  [PARENTHESIZED LATIN SMALL LETTER L]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'l' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x01C9 // ǉ  [LATIN SMALL LETTER LJ]
                => {
                    output[output_pos] = b'l' as u16;
                    output_pos += 1;
                    output[output_pos] = b'j' as u16;
                    output_pos += 1;
                }
                0x1EFB // ỻ  [LATIN SMALL LETTER MIDDLE-WELSH LL]
                => {
                    output[output_pos] = b'l' as u16;
                    output_pos += 1;
                    output[output_pos] = b'l' as u16;
                    output_pos += 1;
                }
                0x02AA // ʪ  [LATIN SMALL LETTER LS DIGRAPH]
                => {
                    output[output_pos] = b'l' as u16;
                    output_pos += 1;
                    output[output_pos] = b's' as u16;
                    output_pos += 1;
                }
                0x02AB // ʫ  [LATIN SMALL LETTER LZ DIGRAPH]
                => {
                    output[output_pos] = b'l' as u16;
                    output_pos += 1;
                    output[output_pos] = b'z' as u16;
                    output_pos += 1;
                }
                0x019C // Ɯ  [LATIN CAPITAL LETTER TURNED M]
                | 0x1D0D // ᴍ  [LATIN LETTER SMALL CAPITAL M]
                | 0x1E3E // Ḿ  [LATIN CAPITAL LETTER M WITH ACUTE]
                | 0x1E40 // Ṁ  [LATIN CAPITAL LETTER M WITH DOT ABOVE]
                | 0x1E42 // Ṃ  [LATIN CAPITAL LETTER M WITH DOT BELOW]
                | 0x24C2 // Ⓜ  [CIRCLED LATIN CAPITAL LETTER M]
                | 0x2C6E // Ɱ  [LATIN CAPITAL LETTER M WITH HOOK]
                | 0xA7FD // ꟽ  [LATIN EPIGRAPHIC LETTER INVERTED M]
                | 0xA7FF // ꟿ  [LATIN EPIGRAPHIC LETTER ARCHAIC M]
                | 0xFF2D // Ｍ  [FULLWIDTH LATIN CAPITAL LETTER M]
                => {
                    output[output_pos] = b'M' as u16;
                    output_pos += 1;
                }
                0x026F // ɯ  [LATIN SMALL LETTER TURNED M]
                | 0x0270 // ɰ  [LATIN SMALL LETTER TURNED M WITH LONG LEG]
                | 0x0271 // ɱ  [LATIN SMALL LETTER M WITH HOOK]
                | 0x1D6F // ᵯ  [LATIN SMALL LETTER M WITH MIDDLE TILDE]
                | 0x1D86 // ᶆ  [LATIN SMALL LETTER M WITH PALATAL HOOK]
                | 0x1E3F // ḿ  [LATIN SMALL LETTER M WITH ACUTE]
                | 0x1E41 // ṁ  [LATIN SMALL LETTER M WITH DOT ABOVE]
                | 0x1E43 // ṃ  [LATIN SMALL LETTER M WITH DOT BELOW]
                | 0x24DC // ⓜ  [CIRCLED LATIN SMALL LETTER M]
                | 0xFF4D // ｍ  [FULLWIDTH LATIN SMALL LETTER M]
                => {
                    output[output_pos] = b'm' as u16;
                    output_pos += 1;
                }
                0x24A8 // ⒨  [PARENTHESIZED LATIN SMALL LETTER M]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'm' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x00D1 // Ñ  [LATIN CAPITAL LETTER N WITH TILDE]
                | 0x0143 // Ń  [LATIN CAPITAL LETTER N WITH ACUTE]
                | 0x0145 // Ņ  [LATIN CAPITAL LETTER N WITH CEDILLA]
                | 0x0147 // Ň  [LATIN CAPITAL LETTER N WITH CARON]
                | 0x014A // Ŋ  http://en.wikipedia.org/wiki/Eng_(letter)  [LATIN CAPITAL LETTER ENG]
                | 0x019D // Ɲ  [LATIN CAPITAL LETTER N WITH LEFT HOOK]
                | 0x01F8 // Ǹ  [LATIN CAPITAL LETTER N WITH GRAVE]
                | 0x0220 // Ƞ  [LATIN CAPITAL LETTER N WITH LONG RIGHT LEG]
                | 0x0274 // ɴ  [LATIN LETTER SMALL CAPITAL N]
                | 0x1D0E // ᴎ  [LATIN LETTER SMALL CAPITAL REVERSED N]
                | 0x1E44 // Ṅ  [LATIN CAPITAL LETTER N WITH DOT ABOVE]
                | 0x1E46 // Ṇ  [LATIN CAPITAL LETTER N WITH DOT BELOW]
                | 0x1E48 // Ṉ  [LATIN CAPITAL LETTER N WITH LINE BELOW]
                | 0x1E4A // Ṋ  [LATIN CAPITAL LETTER N WITH CIRCUMFLEX BELOW]
                | 0x24C3 // Ⓝ  [CIRCLED LATIN CAPITAL LETTER N]
                | 0xFF2E // Ｎ  [FULLWIDTH LATIN CAPITAL LETTER N]
                => {
                    output[output_pos] = b'N' as u16;
                    output_pos += 1;
                }
                0x00F1 // ñ  [LATIN SMALL LETTER N WITH TILDE]
                | 0x0144 // ń  [LATIN SMALL LETTER N WITH ACUTE]
                | 0x0146 // ņ  [LATIN SMALL LETTER N WITH CEDILLA]
                | 0x0148 // ň  [LATIN SMALL LETTER N WITH CARON]
                | 0x0149 // ŉ  [LATIN SMALL LETTER N PRECEDED BY APOSTROPHE]
                | 0x014B // ŋ  http://en.wikipedia.org/wiki/Eng_(letter)  [LATIN SMALL LETTER ENG]
                | 0x019E // ƞ  [LATIN SMALL LETTER N WITH LONG RIGHT LEG]
                | 0x01F9 // ǹ  [LATIN SMALL LETTER N WITH GRAVE]
                | 0x0235 // ȵ  [LATIN SMALL LETTER N WITH CURL]
                | 0x0272 // ɲ  [LATIN SMALL LETTER N WITH LEFT HOOK]
                | 0x0273 // ɳ  [LATIN SMALL LETTER N WITH RETROFLEX HOOK]
                | 0x1D70 // ᵰ  [LATIN SMALL LETTER N WITH MIDDLE TILDE]
                | 0x1D87 // ᶇ  [LATIN SMALL LETTER N WITH PALATAL HOOK]
                | 0x1E45 // ṅ  [LATIN SMALL LETTER N WITH DOT ABOVE]
                | 0x1E47 // ṇ  [LATIN SMALL LETTER N WITH DOT BELOW]
                | 0x1E49 // ṉ  [LATIN SMALL LETTER N WITH LINE BELOW]
                | 0x1E4B // ṋ  [LATIN SMALL LETTER N WITH CIRCUMFLEX BELOW]
                | 0x207F // ⁿ  [SUPERSCRIPT LATIN SMALL LETTER N]
                | 0x24DD // ⓝ  [CIRCLED LATIN SMALL LETTER N]
                | 0xFF4E // ｎ  [FULLWIDTH LATIN SMALL LETTER N]
                => {
                    output[output_pos] = b'n' as u16;
                    output_pos += 1;
                }
                0x01CA // Ǌ  [LATIN CAPITAL LETTER NJ]
                => {
                    output[output_pos] = b'N' as u16;
                    output_pos += 1;
                    output[output_pos] = b'J' as u16;
                    output_pos += 1;
                }
                0x01CB // ǋ  [LATIN CAPITAL LETTER N WITH SMALL LETTER J]
                => {
                    output[output_pos] = b'N' as u16;
                    output_pos += 1;
                    output[output_pos] = b'j' as u16;
                    output_pos += 1;
                }
                0x24A9 // ⒩  [PARENTHESIZED LATIN SMALL LETTER N]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'n' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x01CC // ǌ  [LATIN SMALL LETTER NJ]
                => {
                    output[output_pos] = b'n' as u16;
                    output_pos += 1;
                    output[output_pos] = b'j' as u16;
                    output_pos += 1;
                }
                0x00D2 // Ò  [LATIN CAPITAL LETTER O WITH GRAVE]
                | 0x00D3 // Ó  [LATIN CAPITAL LETTER O WITH ACUTE]
                | 0x00D4 // Ô  [LATIN CAPITAL LETTER O WITH CIRCUMFLEX]
                | 0x00D5 // Õ  [LATIN CAPITAL LETTER O WITH TILDE]
                | 0x00D6 // Ö  [LATIN CAPITAL LETTER O WITH DIAERESIS]
                | 0x00D8 // Ø  [LATIN CAPITAL LETTER O WITH STROKE]
                | 0x014C // Ō  [LATIN CAPITAL LETTER O WITH MACRON]
                | 0x014E // Ŏ  [LATIN CAPITAL LETTER O WITH BREVE]
                | 0x0150 // Ő  [LATIN CAPITAL LETTER O WITH DOUBLE ACUTE]
                | 0x0186 // Ɔ  [LATIN CAPITAL LETTER OPEN O]
                | 0x019F // Ɵ  [LATIN CAPITAL LETTER O WITH MIDDLE TILDE]
                | 0x01A0 // Ơ  [LATIN CAPITAL LETTER O WITH HORN]
                | 0x01D1 // Ǒ  [LATIN CAPITAL LETTER O WITH CARON]
                | 0x01EA // Ǫ  [LATIN CAPITAL LETTER O WITH OGONEK]
                | 0x01EC // Ǭ  [LATIN CAPITAL LETTER O WITH OGONEK AND MACRON]
                | 0x01FE // Ǿ  [LATIN CAPITAL LETTER O WITH STROKE AND ACUTE]
                | 0x020C // Ȍ  [LATIN CAPITAL LETTER O WITH DOUBLE GRAVE]
                | 0x020E // Ȏ  [LATIN CAPITAL LETTER O WITH INVERTED BREVE]
                | 0x022A // Ȫ  [LATIN CAPITAL LETTER O WITH DIAERESIS AND MACRON]
                | 0x022C // Ȭ  [LATIN CAPITAL LETTER O WITH TILDE AND MACRON]
                | 0x022E // Ȯ  [LATIN CAPITAL LETTER O WITH DOT ABOVE]
                | 0x0230 // Ȱ  [LATIN CAPITAL LETTER O WITH DOT ABOVE AND MACRON]
                | 0x1D0F // ᴏ  [LATIN LETTER SMALL CAPITAL O]
                | 0x1D10 // ᴐ  [LATIN LETTER SMALL CAPITAL OPEN O]
                | 0x1E4C // Ṍ  [LATIN CAPITAL LETTER O WITH TILDE AND ACUTE]
                | 0x1E4E // Ṏ  [LATIN CAPITAL LETTER O WITH TILDE AND DIAERESIS]
                | 0x1E50 // Ṑ  [LATIN CAPITAL LETTER O WITH MACRON AND GRAVE]
                | 0x1E52 // Ṓ  [LATIN CAPITAL LETTER O WITH MACRON AND ACUTE]
                | 0x1ECC // Ọ  [LATIN CAPITAL LETTER O WITH DOT BELOW]
                | 0x1ECE // Ỏ  [LATIN CAPITAL LETTER O WITH HOOK ABOVE]
                | 0x1ED0 // Ố  [LATIN CAPITAL LETTER O WITH CIRCUMFLEX AND ACUTE]
                | 0x1ED2 // Ồ  [LATIN CAPITAL LETTER O WITH CIRCUMFLEX AND GRAVE]
                | 0x1ED4 // Ổ  [LATIN CAPITAL LETTER O WITH CIRCUMFLEX AND HOOK ABOVE]
                | 0x1ED6 // Ỗ  [LATIN CAPITAL LETTER O WITH CIRCUMFLEX AND TILDE]
                | 0x1ED8 // Ộ  [LATIN CAPITAL LETTER O WITH CIRCUMFLEX AND DOT BELOW]
                | 0x1EDA // Ớ  [LATIN CAPITAL LETTER O WITH HORN AND ACUTE]
                | 0x1EDC // Ờ  [LATIN CAPITAL LETTER O WITH HORN AND GRAVE]
                | 0x1EDE // Ở  [LATIN CAPITAL LETTER O WITH HORN AND HOOK ABOVE]
                | 0x1EE0 // Ỡ  [LATIN CAPITAL LETTER O WITH HORN AND TILDE]
                | 0x1EE2 // Ợ  [LATIN CAPITAL LETTER O WITH HORN AND DOT BELOW]
                | 0x24C4 // Ⓞ  [CIRCLED LATIN CAPITAL LETTER O]
                | 0xA74A // Ꝋ  [LATIN CAPITAL LETTER O WITH LONG STROKE OVERLAY]
                | 0xA74C // Ꝍ  [LATIN CAPITAL LETTER O WITH LOOP]
                | 0xFF2F // Ｏ  [FULLWIDTH LATIN CAPITAL LETTER O]
                => {
                    output[output_pos] = b'O' as u16;
                    output_pos += 1;
                }
                0x00F2 // ò  [LATIN SMALL LETTER O WITH GRAVE]
                | 0x00F3 // ó  [LATIN SMALL LETTER O WITH ACUTE]
                | 0x00F4 // ô  [LATIN SMALL LETTER O WITH CIRCUMFLEX]
                | 0x00F5 // õ  [LATIN SMALL LETTER O WITH TILDE]
                | 0x00F6 // ö  [LATIN SMALL LETTER O WITH DIAERESIS]
                | 0x00F8 // ø  [LATIN SMALL LETTER O WITH STROKE]
                | 0x014D // ō  [LATIN SMALL LETTER O WITH MACRON]
                | 0x014F // ŏ  [LATIN SMALL LETTER O WITH BREVE]
                | 0x0151 // ő  [LATIN SMALL LETTER O WITH DOUBLE ACUTE]
                | 0x01A1 // ơ  [LATIN SMALL LETTER O WITH HORN]
                | 0x01D2 // ǒ  [LATIN SMALL LETTER O WITH CARON]
                | 0x01EB // ǫ  [LATIN SMALL LETTER O WITH OGONEK]
                | 0x01ED // ǭ  [LATIN SMALL LETTER O WITH OGONEK AND MACRON]
                | 0x01FF // ǿ  [LATIN SMALL LETTER O WITH STROKE AND ACUTE]
                | 0x020D // ȍ  [LATIN SMALL LETTER O WITH DOUBLE GRAVE]
                | 0x020F // ȏ  [LATIN SMALL LETTER O WITH INVERTED BREVE]
                | 0x022B // ȫ  [LATIN SMALL LETTER O WITH DIAERESIS AND MACRON]
                | 0x022D // ȭ  [LATIN SMALL LETTER O WITH TILDE AND MACRON]
                | 0x022F // ȯ  [LATIN SMALL LETTER O WITH DOT ABOVE]
                | 0x0231 // ȱ  [LATIN SMALL LETTER O WITH DOT ABOVE AND MACRON]
                | 0x0254 // ɔ  [LATIN SMALL LETTER OPEN O]
                | 0x0275 // ɵ  [LATIN SMALL LETTER BARRED O]
                | 0x1D16 // ᴖ  [LATIN SMALL LETTER TOP HALF O]
                | 0x1D17 // ᴗ  [LATIN SMALL LETTER BOTTOM HALF O]
                | 0x1D97 // ᶗ  [LATIN SMALL LETTER OPEN O WITH RETROFLEX HOOK]
                | 0x1E4D // ṍ  [LATIN SMALL LETTER O WITH TILDE AND ACUTE]
                | 0x1E4F // ṏ  [LATIN SMALL LETTER O WITH TILDE AND DIAERESIS]
                | 0x1E51 // ṑ  [LATIN SMALL LETTER O WITH MACRON AND GRAVE]
                | 0x1E53 // ṓ  [LATIN SMALL LETTER O WITH MACRON AND ACUTE]
                | 0x1ECD // ọ  [LATIN SMALL LETTER O WITH DOT BELOW]
                | 0x1ECF // ỏ  [LATIN SMALL LETTER O WITH HOOK ABOVE]
                | 0x1ED1 // ố  [LATIN SMALL LETTER O WITH CIRCUMFLEX AND ACUTE]
                | 0x1ED3 // ồ  [LATIN SMALL LETTER O WITH CIRCUMFLEX AND GRAVE]
                | 0x1ED5 // ổ  [LATIN SMALL LETTER O WITH CIRCUMFLEX AND HOOK ABOVE]
                | 0x1ED7 // ỗ  [LATIN SMALL LETTER O WITH CIRCUMFLEX AND TILDE]
                | 0x1ED9 // ộ  [LATIN SMALL LETTER O WITH CIRCUMFLEX AND DOT BELOW]
                | 0x1EDB // ớ  [LATIN SMALL LETTER O WITH HORN AND ACUTE]
                | 0x1EDD // ờ  [LATIN SMALL LETTER O WITH HORN AND GRAVE]
                | 0x1EDF // ở  [LATIN SMALL LETTER O WITH HORN AND HOOK ABOVE]
                | 0x1EE1 // ỡ  [LATIN SMALL LETTER O WITH HORN AND TILDE]
                | 0x1EE3 // ợ  [LATIN SMALL LETTER O WITH HORN AND DOT BELOW]
                | 0x2092 // ₒ  [LATIN SUBSCRIPT SMALL LETTER O]
                | 0x24DE // ⓞ  [CIRCLED LATIN SMALL LETTER O]
                | 0x2C7A // ⱺ  [LATIN SMALL LETTER O WITH LOW RING INSIDE]
                | 0xA74B // ꝋ  [LATIN SMALL LETTER O WITH LONG STROKE OVERLAY]
                | 0xA74D // ꝍ  [LATIN SMALL LETTER O WITH LOOP]
                | 0xFF4F // ｏ  [FULLWIDTH LATIN SMALL LETTER O]
                => {
                    output[output_pos] = b'o' as u16;
                    output_pos += 1;
                }
                0x0152 // Œ  [LATIN CAPITAL LIGATURE OE]
                | 0x0276 // ɶ  [LATIN LETTER SMALL CAPITAL OE]
                => {
                    output[output_pos] = b'O' as u16;
                    output_pos += 1;
                    output[output_pos] = b'E' as u16;
                    output_pos += 1;
                }
                0xA74E // Ꝏ  [LATIN CAPITAL LETTER OO]
                => {
                    output[output_pos] = b'O' as u16;
                    output_pos += 1;
                    output[output_pos] = b'O' as u16;
                    output_pos += 1;
                }
                0x0222 // Ȣ  http://en.wikipedia.org/wiki/OU  [LATIN CAPITAL LETTER OU]
                | 0x1D15 // ᴕ  [LATIN LETTER SMALL CAPITAL OU]
                => {
                    output[output_pos] = b'O' as u16;
                    output_pos += 1;
                    output[output_pos] = b'U' as u16;
                    output_pos += 1;
                }
                0x24AA // ⒪  [PARENTHESIZED LATIN SMALL LETTER O]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'o' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x0153 // œ  [LATIN SMALL LIGATURE OE]
                | 0x1D14 // ᴔ  [LATIN SMALL LETTER TURNED OE]
                => {
                    output[output_pos] = b'o' as u16;
                    output_pos += 1;
                    output[output_pos] = b'e' as u16;
                    output_pos += 1;
                }
                0xA74F // ꝏ  [LATIN SMALL LETTER OO]
                => {
                    output[output_pos] = b'o' as u16;
                    output_pos += 1;
                    output[output_pos] = b'o' as u16;
                    output_pos += 1;
                }
                0x0223 // ȣ  http://en.wikipedia.org/wiki/OU  [LATIN SMALL LETTER OU]
                => {
                    output[output_pos] = b'o' as u16;
                    output_pos += 1;
                    output[output_pos] = b'u' as u16;
                    output_pos += 1;
                }
                0x01A4 // Ƥ  [LATIN CAPITAL LETTER P WITH HOOK]
                | 0x1D18 // ᴘ  [LATIN LETTER SMALL CAPITAL P]
                | 0x1E54 // Ṕ  [LATIN CAPITAL LETTER P WITH ACUTE]
                | 0x1E56 // Ṗ  [LATIN CAPITAL LETTER P WITH DOT ABOVE]
                | 0x24C5 // Ⓟ  [CIRCLED LATIN CAPITAL LETTER P]
                | 0x2C63 // Ᵽ  [LATIN CAPITAL LETTER P WITH STROKE]
                | 0xA750 // Ꝑ  [LATIN CAPITAL LETTER P WITH STROKE THROUGH DESCENDER]
                | 0xA752 // Ꝓ  [LATIN CAPITAL LETTER P WITH FLOURISH]
                | 0xA754 // Ꝕ  [LATIN CAPITAL LETTER P WITH SQUIRREL TAIL]
                | 0xFF30 // Ｐ  [FULLWIDTH LATIN CAPITAL LETTER P]
                => {
                    output[output_pos] = b'P' as u16;
                    output_pos += 1;
                }
                0x01A5 // ƥ  [LATIN SMALL LETTER P WITH HOOK]
                | 0x1D71 // ᵱ  [LATIN SMALL LETTER P WITH MIDDLE TILDE]
                | 0x1D7D // ᵽ  [LATIN SMALL LETTER P WITH STROKE]
                | 0x1D88 // ᶈ  [LATIN SMALL LETTER P WITH PALATAL HOOK]
                | 0x1E55 // ṕ  [LATIN SMALL LETTER P WITH ACUTE]
                | 0x1E57 // ṗ  [LATIN SMALL LETTER P WITH DOT ABOVE]
                | 0x24DF // ⓟ  [CIRCLED LATIN SMALL LETTER P]
                | 0xA751 // ꝑ  [LATIN SMALL LETTER P WITH STROKE THROUGH DESCENDER]
                | 0xA753 // ꝓ  [LATIN SMALL LETTER P WITH FLOURISH]
                | 0xA755 // ꝕ  [LATIN SMALL LETTER P WITH SQUIRREL TAIL]
                | 0xA7FC // ꟼ  [LATIN EPIGRAPHIC LETTER REVERSED P]
                | 0xFF50 // ｐ  [FULLWIDTH LATIN SMALL LETTER P]
                => {
                    output[output_pos] = b'p' as u16;
                    output_pos += 1;
                }
                0x24AB // ⒫  [PARENTHESIZED LATIN SMALL LETTER P]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'p' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x024A // Ɋ  [LATIN CAPITAL LETTER SMALL Q WITH HOOK TAIL]
                | 0x24C6 // Ⓠ  [CIRCLED LATIN CAPITAL LETTER Q]
                | 0xA756 // Ꝗ  [LATIN CAPITAL LETTER Q WITH STROKE THROUGH DESCENDER]
                | 0xA758 // Ꝙ  [LATIN CAPITAL LETTER Q WITH DIAGONAL STROKE]
                | 0xFF31 // Ｑ  [FULLWIDTH LATIN CAPITAL LETTER Q]
                => {
                    output[output_pos] = b'Q' as u16;
                    output_pos += 1;
                }
                0x0138 // ĸ  http://en.wikipedia.org/wiki/Kra_(letter)  [LATIN SMALL LETTER KRA]
                | 0x024B // ɋ  [LATIN SMALL LETTER Q WITH HOOK TAIL]
                | 0x02A0 // ʠ  [LATIN SMALL LETTER Q WITH HOOK]
                | 0x24E0 // ⓠ  [CIRCLED LATIN SMALL LETTER Q]
                | 0xA757 // ꝗ  [LATIN SMALL LETTER Q WITH STROKE THROUGH DESCENDER]
                | 0xA759 // ꝙ  [LATIN SMALL LETTER Q WITH DIAGONAL STROKE]
                | 0xFF51 // ｑ  [FULLWIDTH LATIN SMALL LETTER Q]
                => {
                    output[output_pos] = b'q' as u16;
                    output_pos += 1;
                }
                0x24AC // ⒬  [PARENTHESIZED LATIN SMALL LETTER Q]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'q' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x0239 // ȹ  [LATIN SMALL LETTER QP DIGRAPH]
                => {
                    output[output_pos] = b'q' as u16;
                    output_pos += 1;
                    output[output_pos] = b'p' as u16;
                    output_pos += 1;
                }
                0x0154 // Ŕ  [LATIN CAPITAL LETTER R WITH ACUTE]
                | 0x0156 // Ŗ  [LATIN CAPITAL LETTER R WITH CEDILLA]
                | 0x0158 // Ř  [LATIN CAPITAL LETTER R WITH CARON]
                | 0x0210 // Ȓ  [LATIN CAPITAL LETTER R WITH DOUBLE GRAVE]
                | 0x0212 // Ȓ  [LATIN CAPITAL LETTER R WITH INVERTED BREVE]
                | 0x024C // Ɍ  [LATIN CAPITAL LETTER R WITH STROKE]
                | 0x0280 // ʀ  [LATIN LETTER SMALL CAPITAL R]
                | 0x0281 // ʁ  [LATIN LETTER SMALL CAPITAL INVERTED R]
                | 0x1D19 // ᴙ  [LATIN LETTER SMALL CAPITAL REVERSED R]
                | 0x1D1A // ᴚ  [LATIN LETTER SMALL CAPITAL TURNED R]
                | 0x1E58 // Ṙ  [LATIN CAPITAL LETTER R WITH DOT ABOVE]
                | 0x1E5A // Ṛ  [LATIN CAPITAL LETTER R WITH DOT BELOW]
                | 0x1E5C // Ṝ  [LATIN CAPITAL LETTER R WITH DOT BELOW AND MACRON]
                | 0x1E5E // Ṟ  [LATIN CAPITAL LETTER R WITH LINE BELOW]
                | 0x24C7 // Ⓡ  [CIRCLED LATIN CAPITAL LETTER R]
                | 0x2C64 // Ɽ  [LATIN CAPITAL LETTER R WITH TAIL]
                | 0xA75A // Ꝛ  [LATIN CAPITAL LETTER R ROTUNDA]
                | 0xA782 // Ꞃ  [LATIN CAPITAL LETTER INSULAR R]
                | 0xFF32 // Ｒ  [FULLWIDTH LATIN CAPITAL LETTER R]
                => {
                    output[output_pos] = b'R' as u16;
                    output_pos += 1;
                }
                0x0155 // ŕ  [LATIN SMALL LETTER R WITH ACUTE]
                | 0x0157 // ŗ  [LATIN SMALL LETTER R WITH CEDILLA]
                | 0x0159 // ř  [LATIN SMALL LETTER R WITH CARON]
                | 0x0211 // ȑ  [LATIN SMALL LETTER R WITH DOUBLE GRAVE]
                | 0x0213 // ȓ  [LATIN SMALL LETTER R WITH INVERTED BREVE]
                | 0x024D // ɍ  [LATIN SMALL LETTER R WITH STROKE]
                | 0x027C // ɼ  [LATIN SMALL LETTER R WITH LONG LEG]
                | 0x027D // ɽ  [LATIN SMALL LETTER R WITH TAIL]
                | 0x027E // ɾ  [LATIN SMALL LETTER R WITH FISHHOOK]
                | 0x027F // ɿ  [LATIN SMALL LETTER REVERSED R WITH FISHHOOK]
                | 0x1D63 // ᵣ  [LATIN SUBSCRIPT SMALL LETTER R]
                | 0x1D72 // ᵲ  [LATIN SMALL LETTER R WITH MIDDLE TILDE]
                | 0x1D73 // ᵳ  [LATIN SMALL LETTER R WITH FISHHOOK AND MIDDLE TILDE]
                | 0x1D89 // ᶉ  [LATIN SMALL LETTER R WITH PALATAL HOOK]
                | 0x1E59 // ṙ  [LATIN SMALL LETTER R WITH DOT ABOVE]
                | 0x1E5B // ṛ  [LATIN SMALL LETTER R WITH DOT BELOW]
                | 0x1E5D // ṝ  [LATIN SMALL LETTER R WITH DOT BELOW AND MACRON]
                | 0x1E5F // ṟ  [LATIN SMALL LETTER R WITH LINE BELOW]
                | 0x24E1 // ⓡ  [CIRCLED LATIN SMALL LETTER R]
                | 0xA75B // ꝛ  [LATIN SMALL LETTER R ROTUNDA]
                | 0xA783 // ꞃ  [LATIN SMALL LETTER INSULAR R]
                | 0xFF52 // ｒ  [FULLWIDTH LATIN SMALL LETTER R]
                => {
                    output[output_pos] = b'r' as u16;
                    output_pos += 1;
                }
                0x24AD // ⒭  [PARENTHESIZED LATIN SMALL LETTER R]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'r' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x015A // Ś  [LATIN CAPITAL LETTER S WITH ACUTE]
                | 0x015C // Ŝ  [LATIN CAPITAL LETTER S WITH CIRCUMFLEX]
                | 0x015E // Ş  [LATIN CAPITAL LETTER S WITH CEDILLA]
                | 0x0160 // Š  [LATIN CAPITAL LETTER S WITH CARON]
                | 0x0218 // Ș  [LATIN CAPITAL LETTER S WITH COMMA BELOW]
                | 0x1E60 // Ṡ  [LATIN CAPITAL LETTER S WITH DOT ABOVE]
                | 0x1E62 // Ṣ  [LATIN CAPITAL LETTER S WITH DOT BELOW]
                | 0x1E64 // Ṥ  [LATIN CAPITAL LETTER S WITH ACUTE AND DOT ABOVE]
                | 0x1E66 // Ṧ  [LATIN CAPITAL LETTER S WITH CARON AND DOT ABOVE]
                | 0x1E68 // Ṩ  [LATIN CAPITAL LETTER S WITH DOT BELOW AND DOT ABOVE]
                | 0x24C8 // Ⓢ  [CIRCLED LATIN CAPITAL LETTER S]
                | 0xA731 // ꜱ  [LATIN LETTER SMALL CAPITAL S]
                | 0xA785 // ꞅ  [LATIN SMALL LETTER INSULAR S]
                | 0xFF33 // Ｓ  [FULLWIDTH LATIN CAPITAL LETTER S]
                => {
                    output[output_pos] = b'S' as u16;
                    output_pos += 1;
                }
                0x015B // ś  [LATIN SMALL LETTER S WITH ACUTE]
                | 0x015D // ŝ  [LATIN SMALL LETTER S WITH CIRCUMFLEX]
                | 0x015F // ş  [LATIN SMALL LETTER S WITH CEDILLA]
                | 0x0161 // š  [LATIN SMALL LETTER S WITH CARON]
                | 0x017F // ſ  http://en.wikipedia.org/wiki/Long_S  [LATIN SMALL LETTER LONG S]
                | 0x0219 // ș  [LATIN SMALL LETTER S WITH COMMA BELOW]
                | 0x023F // ȿ  [LATIN SMALL LETTER S WITH SWASH TAIL]
                | 0x0282 // ʂ  [LATIN SMALL LETTER S WITH HOOK]
                | 0x1D74 // ᵴ  [LATIN SMALL LETTER S WITH MIDDLE TILDE]
                | 0x1D8A // ᶊ  [LATIN SMALL LETTER S WITH PALATAL HOOK]
                | 0x1E61 // ṡ  [LATIN SMALL LETTER S WITH DOT ABOVE]
                | 0x1E63 // ṣ  [LATIN SMALL LETTER S WITH DOT BELOW]
                | 0x1E65 // ṥ  [LATIN SMALL LETTER S WITH ACUTE AND DOT ABOVE]
                | 0x1E67 // ṧ  [LATIN SMALL LETTER S WITH CARON AND DOT ABOVE]
                | 0x1E69 // ṩ  [LATIN SMALL LETTER S WITH DOT BELOW AND DOT ABOVE]
                | 0x1E9C // ẜ  [LATIN SMALL LETTER LONG S WITH DIAGONAL STROKE]
                | 0x1E9D // ẝ  [LATIN SMALL LETTER LONG S WITH HIGH STROKE]
                | 0x24E2 // ⓢ  [CIRCLED LATIN SMALL LETTER S]
                | 0xA784 // Ꞅ  [LATIN CAPITAL LETTER INSULAR S]
                | 0xFF53 // ｓ  [FULLWIDTH LATIN SMALL LETTER S]
                => {
                    output[output_pos] = b's' as u16;
                    output_pos += 1;
                }
                0x1E9E // ẞ  [LATIN CAPITAL LETTER SHARP S]
                => {
                    output[output_pos] = b'S' as u16;
                    output_pos += 1;
                    output[output_pos] = b'S' as u16;
                    output_pos += 1;
                }
                0x24AE // ⒮  [PARENTHESIZED LATIN SMALL LETTER S]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b's' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x00DF // ß  [LATIN SMALL LETTER SHARP S]
                => {
                    output[output_pos] = b's' as u16;
                    output_pos += 1;
                    output[output_pos] = b's' as u16;
                    output_pos += 1;
                }
                0xFB06 // ﬆ  [LATIN SMALL LIGATURE ST]
                => {
                    output[output_pos] = b's' as u16;
                    output_pos += 1;
                    output[output_pos] = b't' as u16;
                    output_pos += 1;
                }
                0x0162 // Ţ  [LATIN CAPITAL LETTER T WITH CEDILLA]
                | 0x0164 // Ť  [LATIN CAPITAL LETTER T WITH CARON]
                | 0x0166 // Ŧ  [LATIN CAPITAL LETTER T WITH STROKE]
                | 0x01AC // Ƭ  [LATIN CAPITAL LETTER T WITH HOOK]
                | 0x01AE // Ʈ  [LATIN CAPITAL LETTER T WITH RETROFLEX HOOK]
                | 0x021A // Ț  [LATIN CAPITAL LETTER T WITH COMMA BELOW]
                | 0x023E // Ⱦ  [LATIN CAPITAL LETTER T WITH DIAGONAL STROKE]
                | 0x1D1B // ᴛ  [LATIN LETTER SMALL CAPITAL T]
                | 0x1E6A // Ṫ  [LATIN CAPITAL LETTER T WITH DOT ABOVE]
                | 0x1E6C // Ṭ  [LATIN CAPITAL LETTER T WITH DOT BELOW]
                | 0x1E6E // Ṯ  [LATIN CAPITAL LETTER T WITH LINE BELOW]
                | 0x1E70 // Ṱ  [LATIN CAPITAL LETTER T WITH CIRCUMFLEX BELOW]
                | 0x24C9 // Ⓣ  [CIRCLED LATIN CAPITAL LETTER T]
                | 0xA786 // Ꞇ  [LATIN CAPITAL LETTER INSULAR T]
                | 0xFF34 // Ｔ  [FULLWIDTH LATIN CAPITAL LETTER T]
                => {
                    output[output_pos] = b'T' as u16;
                    output_pos += 1;
                }
                0x0163 // ţ  [LATIN SMALL LETTER T WITH CEDILLA]
                | 0x0165 // ť  [LATIN SMALL LETTER T WITH CARON]
                | 0x0167 // ŧ  [LATIN SMALL LETTER T WITH STROKE]
                | 0x01AB // ƫ  [LATIN SMALL LETTER T WITH PALATAL HOOK]
                | 0x01AD // ƭ  [LATIN SMALL LETTER T WITH HOOK]
                | 0x021B // ț  [LATIN SMALL LETTER T WITH COMMA BELOW]
                | 0x0236 // ȶ  [LATIN SMALL LETTER T WITH CURL]
                | 0x0287 // ʇ  [LATIN SMALL LETTER TURNED T]
                | 0x0288 // ʈ  [LATIN SMALL LETTER T WITH RETROFLEX HOOK]
                | 0x1D75 // ᵵ  [LATIN SMALL LETTER T WITH MIDDLE TILDE]
                | 0x1E6B // ṫ  [LATIN SMALL LETTER T WITH DOT ABOVE]
                | 0x1E6D // ṭ  [LATIN SMALL LETTER T WITH DOT BELOW]
                | 0x1E6F // ṯ  [LATIN SMALL LETTER T WITH LINE BELOW]
                | 0x1E71 // ṱ  [LATIN SMALL LETTER T WITH CIRCUMFLEX BELOW]
                | 0x1E97 // ẗ  [LATIN SMALL LETTER T WITH DIAERESIS]
                | 0x24E3 // ⓣ  [CIRCLED LATIN SMALL LETTER T]
                | 0x2C66 // ⱦ  [LATIN SMALL LETTER T WITH DIAGONAL STROKE]
                | 0xFF54 // ｔ  [FULLWIDTH LATIN SMALL LETTER T]
                => {
                    output[output_pos] = b't' as u16;
                    output_pos += 1;
                }
                0x00DE // Þ  [LATIN CAPITAL LETTER THORN]
                | 0xA766 // Ꝧ  [LATIN CAPITAL LETTER THORN WITH STROKE THROUGH DESCENDER]
                => {
                    output[output_pos] = b'T' as u16;
                    output_pos += 1;
                    output[output_pos] = b'H' as u16;
                    output_pos += 1;
                }
                0xA728 // Ꜩ  [LATIN CAPITAL LETTER TZ]
                => {
                    output[output_pos] = b'T' as u16;
                    output_pos += 1;
                    output[output_pos] = b'Z' as u16;
                    output_pos += 1;
                }
                0x24AF // ⒯  [PARENTHESIZED LATIN SMALL LETTER T]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b't' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x02A8 // ʨ  [LATIN SMALL LETTER TC DIGRAPH WITH CURL]
                => {
                    output[output_pos] = b't' as u16;
                    output_pos += 1;
                    output[output_pos] = b'c' as u16;
                    output_pos += 1;
                }
                0x00FE // þ  [LATIN SMALL LETTER THORN]
                | 0x1D7A // ᵺ  [LATIN SMALL LETTER TH WITH STRIKETHROUGH]
                | 0xA767 // ꝧ  [LATIN SMALL LETTER THORN WITH STROKE THROUGH DESCENDER]
                => {
                    output[output_pos] = b't' as u16;
                    output_pos += 1;
                    output[output_pos] = b'h' as u16;
                    output_pos += 1;
                }
                0x02A6 // ʦ  [LATIN SMALL LETTER TS DIGRAPH]
                => {
                    output[output_pos] = b't' as u16;
                    output_pos += 1;
                    output[output_pos] = b's' as u16;
                    output_pos += 1;
                }
                0xA729 // ꜩ  [LATIN SMALL LETTER TZ]
                => {
                    output[output_pos] = b't' as u16;
                    output_pos += 1;
                    output[output_pos] = b'z' as u16;
                    output_pos += 1;
                }
                0x00D9 // Ù  [LATIN CAPITAL LETTER U WITH GRAVE]
                | 0x00DA // Ú  [LATIN CAPITAL LETTER U WITH ACUTE]
                | 0x00DB // Û  [LATIN CAPITAL LETTER U WITH CIRCUMFLEX]
                | 0x00DC // Ü  [LATIN CAPITAL LETTER U WITH DIAERESIS]
                | 0x0168 // Ũ  [LATIN CAPITAL LETTER U WITH TILDE]
                | 0x016A // Ū  [LATIN CAPITAL LETTER U WITH MACRON]
                | 0x016C // Ŭ  [LATIN CAPITAL LETTER U WITH BREVE]
                | 0x016E // Ů  [LATIN CAPITAL LETTER U WITH RING ABOVE]
                | 0x0170 // Ű  [LATIN CAPITAL LETTER U WITH DOUBLE ACUTE]
                | 0x0172 // Ų  [LATIN CAPITAL LETTER U WITH OGONEK]
                | 0x01AF // Ư  [LATIN CAPITAL LETTER U WITH HORN]
                | 0x01D3 // Ǔ  [LATIN CAPITAL LETTER U WITH CARON]
                | 0x01D5 // Ǖ  [LATIN CAPITAL LETTER U WITH DIAERESIS AND MACRON]
                | 0x01D7 // Ǘ  [LATIN CAPITAL LETTER U WITH DIAERESIS AND ACUTE]
                | 0x01D9 // Ǚ  [LATIN CAPITAL LETTER U WITH DIAERESIS AND CARON]
                | 0x01DB // Ǜ  [LATIN CAPITAL LETTER U WITH DIAERESIS AND GRAVE]
                | 0x0214 // Ȕ  [LATIN CAPITAL LETTER U WITH DOUBLE GRAVE]
                | 0x0216 // Ȗ  [LATIN CAPITAL LETTER U WITH INVERTED BREVE]
                | 0x0244 // Ʉ  [LATIN CAPITAL LETTER U BAR]
                | 0x1D1C // ᴜ  [LATIN LETTER SMALL CAPITAL U]
                | 0x1D7E // ᵾ  [LATIN SMALL CAPITAL LETTER U WITH STROKE]
                | 0x1E72 // Ṳ  [LATIN CAPITAL LETTER U WITH DIAERESIS BELOW]
                | 0x1E74 // Ṵ  [LATIN CAPITAL LETTER U WITH TILDE BELOW]
                | 0x1E76 // Ṷ  [LATIN CAPITAL LETTER U WITH CIRCUMFLEX BELOW]
                | 0x1E78 // Ṹ  [LATIN CAPITAL LETTER U WITH TILDE AND ACUTE]
                | 0x1E7A // Ṻ  [LATIN CAPITAL LETTER U WITH MACRON AND DIAERESIS]
                | 0x1EE4 // Ụ  [LATIN CAPITAL LETTER U WITH DOT BELOW]
                | 0x1EE6 // Ủ  [LATIN CAPITAL LETTER U WITH HOOK ABOVE]
                | 0x1EE8 // Ứ  [LATIN CAPITAL LETTER U WITH HORN AND ACUTE]
                | 0x1EEA // Ừ  [LATIN CAPITAL LETTER U WITH HORN AND GRAVE]
                | 0x1EEC // Ử  [LATIN CAPITAL LETTER U WITH HORN AND HOOK ABOVE]
                | 0x1EEE // Ữ  [LATIN CAPITAL LETTER U WITH HORN AND TILDE]
                | 0x1EF0 // Ự  [LATIN CAPITAL LETTER U WITH HORN AND DOT BELOW]
                | 0x24CA // Ⓤ  [CIRCLED LATIN CAPITAL LETTER U]
                | 0xFF35 // Ｕ  [FULLWIDTH LATIN CAPITAL LETTER U]
                => {
                    output[output_pos] = b'U' as u16;
                    output_pos += 1;
                }
                0x00F9 // ù  [LATIN SMALL LETTER U WITH GRAVE]
                | 0x00FA // ú  [LATIN SMALL LETTER U WITH ACUTE]
                | 0x00FB // û  [LATIN SMALL LETTER U WITH CIRCUMFLEX]
                | 0x00FC // ü  [LATIN SMALL LETTER U WITH DIAERESIS]
                | 0x0169 // ũ  [LATIN SMALL LETTER U WITH TILDE]
                | 0x016B // ū  [LATIN SMALL LETTER U WITH MACRON]
                | 0x016D // ŭ  [LATIN SMALL LETTER U WITH BREVE]
                | 0x016F // ů  [LATIN SMALL LETTER U WITH RING ABOVE]
                | 0x0171 // ű  [LATIN SMALL LETTER U WITH DOUBLE ACUTE]
                | 0x0173 // ų  [LATIN SMALL LETTER U WITH OGONEK]
                | 0x01B0 // ư  [LATIN SMALL LETTER U WITH HORN]
                | 0x01D4 // ǔ  [LATIN SMALL LETTER U WITH CARON]
                | 0x01D6 // ǖ  [LATIN SMALL LETTER U WITH DIAERESIS AND MACRON]
                | 0x01D8 // ǘ  [LATIN SMALL LETTER U WITH DIAERESIS AND ACUTE]
                | 0x01DA // ǚ  [LATIN SMALL LETTER U WITH DIAERESIS AND CARON]
                | 0x01DC // ǜ  [LATIN SMALL LETTER U WITH DIAERESIS AND GRAVE]
                | 0x0215 // ȕ  [LATIN SMALL LETTER U WITH DOUBLE GRAVE]
                | 0x0217 // ȗ  [LATIN SMALL LETTER U WITH INVERTED BREVE]
                | 0x0289 // ʉ  [LATIN SMALL LETTER U BAR]
                | 0x1D64 // ᵤ  [LATIN SUBSCRIPT SMALL LETTER U]
                | 0x1D99 // ᶙ  [LATIN SMALL LETTER U WITH RETROFLEX HOOK]
                | 0x1E73 // ṳ  [LATIN SMALL LETTER U WITH DIAERESIS BELOW]
                | 0x1E75 // ṵ  [LATIN SMALL LETTER U WITH TILDE BELOW]
                | 0x1E77 // ṷ  [LATIN SMALL LETTER U WITH CIRCUMFLEX BELOW]
                | 0x1E79 // ṹ  [LATIN SMALL LETTER U WITH TILDE AND ACUTE]
                | 0x1E7B // ṻ  [LATIN SMALL LETTER U WITH MACRON AND DIAERESIS]
                | 0x1EE5 // ụ  [LATIN SMALL LETTER U WITH DOT BELOW]
                | 0x1EE7 // ủ  [LATIN SMALL LETTER U WITH HOOK ABOVE]
                | 0x1EE9 // ứ  [LATIN SMALL LETTER U WITH HORN AND ACUTE]
                | 0x1EEB // ừ  [LATIN SMALL LETTER U WITH HORN AND GRAVE]
                | 0x1EED // ử  [LATIN SMALL LETTER U WITH HORN AND HOOK ABOVE]
                | 0x1EEF // ữ  [LATIN SMALL LETTER U WITH HORN AND TILDE]
                | 0x1EF1 // ự  [LATIN SMALL LETTER U WITH HORN AND DOT BELOW]
                | 0x24E4 // ⓤ  [CIRCLED LATIN SMALL LETTER U]
                | 0xFF55 // ｕ  [FULLWIDTH LATIN SMALL LETTER U]
                => {
                    output[output_pos] = b'u' as u16;
                    output_pos += 1;
                }
                0x24B0 // ⒰  [PARENTHESIZED LATIN SMALL LETTER U]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'u' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x1D6B // ᵫ  [LATIN SMALL LETTER UE]
                => {
                    output[output_pos] = b'u' as u16;
                    output_pos += 1;
                    output[output_pos] = b'e' as u16;
                    output_pos += 1;
                }
                0x01B2 // Ʋ  [LATIN CAPITAL LETTER V WITH HOOK]
                | 0x0245 // Ʌ  [LATIN CAPITAL LETTER TURNED V]
                | 0x1D20 // ᴠ  [LATIN LETTER SMALL CAPITAL V]
                | 0x1E7C // Ṽ  [LATIN CAPITAL LETTER V WITH TILDE]
                | 0x1E7E // Ṿ  [LATIN CAPITAL LETTER V WITH DOT BELOW]
                | 0x1EFC // Ỽ  [LATIN CAPITAL LETTER MIDDLE-WELSH V]
                | 0x24CB // Ⓥ  [CIRCLED LATIN CAPITAL LETTER V]
                | 0xA75E // Ꝟ  [LATIN CAPITAL LETTER V WITH DIAGONAL STROKE]
                | 0xA768 // Ꝩ  [LATIN CAPITAL LETTER VEND]
                | 0xFF36 // Ｖ  [FULLWIDTH LATIN CAPITAL LETTER V]
                => {
                    output[output_pos] = b'V' as u16;
                    output_pos += 1;
                }
                0x028B // ʋ  [LATIN SMALL LETTER V WITH HOOK]
                | 0x028C // ʌ  [LATIN SMALL LETTER TURNED V]
                | 0x1D65 // ᵥ  [LATIN SUBSCRIPT SMALL LETTER V]
                | 0x1D8C // ᶌ  [LATIN SMALL LETTER V WITH PALATAL HOOK]
                | 0x1E7D // ṽ  [LATIN SMALL LETTER V WITH TILDE]
                | 0x1E7F // ṿ  [LATIN SMALL LETTER V WITH DOT BELOW]
                | 0x24E5 // ⓥ  [CIRCLED LATIN SMALL LETTER V]
                | 0x2C71 // ⱱ  [LATIN SMALL LETTER V WITH RIGHT HOOK]
                | 0x2C74 // ⱴ  [LATIN SMALL LETTER V WITH CURL]
                | 0xA75F // ꝟ  [LATIN SMALL LETTER V WITH DIAGONAL STROKE]
                | 0xFF56 // ｖ  [FULLWIDTH LATIN SMALL LETTER V]
                => {
                    output[output_pos] = b'v' as u16;
                    output_pos += 1;
                }
                0xA760 // Ꝡ  [LATIN CAPITAL LETTER VY]
                => {
                    output[output_pos] = b'V' as u16;
                    output_pos += 1;
                    output[output_pos] = b'Y' as u16;
                    output_pos += 1;
                }
                0x24B1 // ⒱  [PARENTHESIZED LATIN SMALL LETTER V]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'v' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0xA761 // ꝡ  [LATIN SMALL LETTER VY]
                => {
                    output[output_pos] = b'v' as u16;
                    output_pos += 1;
                    output[output_pos] = b'y' as u16;
                    output_pos += 1;
                }
                0x0174 // Ŵ  [LATIN CAPITAL LETTER W WITH CIRCUMFLEX]
                | 0x01F7 // Ƿ  http://en.wikipedia.org/wiki/Wynn  [LATIN CAPITAL LETTER WYNN]
                | 0x1D21 // ᴡ  [LATIN LETTER SMALL CAPITAL W]
                | 0x1E80 // Ẁ  [LATIN CAPITAL LETTER W WITH GRAVE]
                | 0x1E82 // Ẃ  [LATIN CAPITAL LETTER W WITH ACUTE]
                | 0x1E84 // Ẅ  [LATIN CAPITAL LETTER W WITH DIAERESIS]
                | 0x1E86 // Ẇ  [LATIN CAPITAL LETTER W WITH DOT ABOVE]
                | 0x1E88 // Ẉ  [LATIN CAPITAL LETTER W WITH DOT BELOW]
                | 0x24CC // Ⓦ  [CIRCLED LATIN CAPITAL LETTER W]
                | 0x2C72 // Ⱳ  [LATIN CAPITAL LETTER W WITH HOOK]
                | 0xFF37 // Ｗ  [FULLWIDTH LATIN CAPITAL LETTER W]
                => {
                    output[output_pos] = b'W' as u16;
                    output_pos += 1;
                }
                0x0175 // ŵ  [LATIN SMALL LETTER W WITH CIRCUMFLEX]
                | 0x01BF // ƿ  http://en.wikipedia.org/wiki/Wynn  [LATIN LETTER WYNN]
                | 0x028D // ʍ  [LATIN SMALL LETTER TURNED W]
                | 0x1E81 // ẁ  [LATIN SMALL LETTER W WITH GRAVE]
                | 0x1E83 // ẃ  [LATIN SMALL LETTER W WITH ACUTE]
                | 0x1E85 // ẅ  [LATIN SMALL LETTER W WITH DIAERESIS]
                | 0x1E87 // ẇ  [LATIN SMALL LETTER W WITH DOT ABOVE]
                | 0x1E89 // ẉ  [LATIN SMALL LETTER W WITH DOT BELOW]
                | 0x1E98 // ẘ  [LATIN SMALL LETTER W WITH RING ABOVE]
                | 0x24E6 // ⓦ  [CIRCLED LATIN SMALL LETTER W]
                | 0x2C73 // ⱳ  [LATIN SMALL LETTER W WITH HOOK]
                | 0xFF57 // ｗ  [FULLWIDTH LATIN SMALL LETTER W]
                => {
                    output[output_pos] = b'w' as u16;
                    output_pos += 1;
                }
                0x24B2 // ⒲  [PARENTHESIZED LATIN SMALL LETTER W]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'w' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x1E8A // Ẋ  [LATIN CAPITAL LETTER X WITH DOT ABOVE]
                | 0x1E8C // Ẍ  [LATIN CAPITAL LETTER X WITH DIAERESIS]
                | 0x24CD // Ⓧ  [CIRCLED LATIN CAPITAL LETTER X]
                | 0xFF38 // Ｘ  [FULLWIDTH LATIN CAPITAL LETTER X]
                => {
                    output[output_pos] = b'X' as u16;
                    output_pos += 1;
                }
                0x1D8D // ᶍ  [LATIN SMALL LETTER X WITH PALATAL HOOK]
                | 0x1E8B // ẋ  [LATIN SMALL LETTER X WITH DOT ABOVE]
                | 0x1E8D // ẍ  [LATIN SMALL LETTER X WITH DIAERESIS]
                | 0x2093 // ₓ  [LATIN SUBSCRIPT SMALL LETTER X]
                | 0x24E7 // ⓧ  [CIRCLED LATIN SMALL LETTER X]
                | 0xFF58 // ｘ  [FULLWIDTH LATIN SMALL LETTER X]
                => {
                    output[output_pos] = b'x' as u16;
                    output_pos += 1;
                }
                0x24B3 // ⒳  [PARENTHESIZED LATIN SMALL LETTER X]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'x' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x00DD // Ý  [LATIN CAPITAL LETTER Y WITH ACUTE]
                | 0x0176 // Ŷ  [LATIN CAPITAL LETTER Y WITH CIRCUMFLEX]
                | 0x0178 // Ÿ  [LATIN CAPITAL LETTER Y WITH DIAERESIS]
                | 0x01B3 // Ƴ  [LATIN CAPITAL LETTER Y WITH HOOK]
                | 0x0232 // Ȳ  [LATIN CAPITAL LETTER Y WITH MACRON]
                | 0x024E // Ɏ  [LATIN CAPITAL LETTER Y WITH STROKE]
                | 0x028F // ʏ  [LATIN LETTER SMALL CAPITAL Y]
                | 0x1E8E // Ẏ  [LATIN CAPITAL LETTER Y WITH DOT ABOVE]
                | 0x1EF2 // Ỳ  [LATIN CAPITAL LETTER Y WITH GRAVE]
                | 0x1EF4 // Ỵ  [LATIN CAPITAL LETTER Y WITH DOT BELOW]
                | 0x1EF6 // Ỷ  [LATIN CAPITAL LETTER Y WITH HOOK ABOVE]
                | 0x1EF8 // Ỹ  [LATIN CAPITAL LETTER Y WITH TILDE]
                | 0x1EFE // Ỿ  [LATIN CAPITAL LETTER Y WITH LOOP]
                | 0x24CE // Ⓨ  [CIRCLED LATIN CAPITAL LETTER Y]
                | 0xFF39 // Ｙ  [FULLWIDTH LATIN CAPITAL LETTER Y]
                => {
                    output[output_pos] = b'Y' as u16;
                    output_pos += 1;
                }
                0x00FD // ý  [LATIN SMALL LETTER Y WITH ACUTE]
                | 0x00FF // ÿ  [LATIN SMALL LETTER Y WITH DIAERESIS]
                | 0x0177 // ŷ  [LATIN SMALL LETTER Y WITH CIRCUMFLEX]
                | 0x01B4 // ƴ  [LATIN SMALL LETTER Y WITH HOOK]
                | 0x0233 // ȳ  [LATIN SMALL LETTER Y WITH MACRON]
                | 0x024F // ɏ  [LATIN SMALL LETTER Y WITH STROKE]
                | 0x028E // ʎ  [LATIN SMALL LETTER TURNED Y]
                | 0x1E8F // ẏ  [LATIN SMALL LETTER Y WITH DOT ABOVE]
                | 0x1E99 // ẙ  [LATIN SMALL LETTER Y WITH RING ABOVE]
                | 0x1EF3 // ỳ  [LATIN SMALL LETTER Y WITH GRAVE]
                | 0x1EF5 // ỵ  [LATIN SMALL LETTER Y WITH DOT BELOW]
                | 0x1EF7 // ỷ  [LATIN SMALL LETTER Y WITH HOOK ABOVE]
                | 0x1EF9 // ỹ  [LATIN SMALL LETTER Y WITH TILDE]
                | 0x1EFF // ỿ  [LATIN SMALL LETTER Y WITH LOOP]
                | 0x24E8 // ⓨ  [CIRCLED LATIN SMALL LETTER Y]
                | 0xFF59 // ｙ  [FULLWIDTH LATIN SMALL LETTER Y]
                => {
                    output[output_pos] = b'y' as u16;
                    output_pos += 1;
                }
                0x24B4 // ⒴  [PARENTHESIZED LATIN SMALL LETTER Y]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'y' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x0179 // Ź  [LATIN CAPITAL LETTER Z WITH ACUTE]
                | 0x017B // Ż  [LATIN CAPITAL LETTER Z WITH DOT ABOVE]
                | 0x017D // Ž  [LATIN CAPITAL LETTER Z WITH CARON]
                | 0x01B5 // Ƶ  [LATIN CAPITAL LETTER Z WITH STROKE]
                | 0x021C // Ȝ  http://en.wikipedia.org/wiki/Yogh  [LATIN CAPITAL LETTER YOGH]
                | 0x0224 // Ȥ  [LATIN CAPITAL LETTER Z WITH HOOK]
                | 0x1D22 // ᴢ  [LATIN LETTER SMALL CAPITAL Z]
                | 0x1E90 // Ẑ  [LATIN CAPITAL LETTER Z WITH CIRCUMFLEX]
                | 0x1E92 // Ẓ  [LATIN CAPITAL LETTER Z WITH DOT BELOW]
                | 0x1E94 // Ẕ  [LATIN CAPITAL LETTER Z WITH LINE BELOW]
                | 0x24CF // Ⓩ  [CIRCLED LATIN CAPITAL LETTER Z]
                | 0x2C6B // Ⱬ  [LATIN CAPITAL LETTER Z WITH DESCENDER]
                | 0xA762 // Ꝣ  [LATIN CAPITAL LETTER VISIGOTHIC Z]
                | 0xFF3A // Ｚ  [FULLWIDTH LATIN CAPITAL LETTER Z]
                => {
                    output[output_pos] = b'Z' as u16;
                    output_pos += 1;
                }
                0x017A // ź  [LATIN SMALL LETTER Z WITH ACUTE]
                | 0x017C // ż  [LATIN SMALL LETTER Z WITH DOT ABOVE]
                | 0x017E // ž  [LATIN SMALL LETTER Z WITH CARON]
                | 0x01B6 // ƶ  [LATIN SMALL LETTER Z WITH STROKE]
                | 0x021D // ȝ  http://en.wikipedia.org/wiki/Yogh  [LATIN SMALL LETTER YOGH]
                | 0x0225 // ȥ  [LATIN SMALL LETTER Z WITH HOOK]
                | 0x0240 // ɀ  [LATIN SMALL LETTER Z WITH SWASH TAIL]
                | 0x0290 // ʐ  [LATIN SMALL LETTER Z WITH RETROFLEX HOOK]
                | 0x0291 // ʑ  [LATIN SMALL LETTER Z WITH CURL]
                | 0x1D76 // ᵶ  [LATIN SMALL LETTER Z WITH MIDDLE TILDE]
                | 0x1D8E // ᶎ  [LATIN SMALL LETTER Z WITH PALATAL HOOK]
                | 0x1E91 // ẑ  [LATIN SMALL LETTER Z WITH CIRCUMFLEX]
                | 0x1E93 // ẓ  [LATIN SMALL LETTER Z WITH DOT BELOW]
                | 0x1E95 // ẕ  [LATIN SMALL LETTER Z WITH LINE BELOW]
                | 0x24E9 // ⓩ  [CIRCLED LATIN SMALL LETTER Z]
                | 0x2C6C // ⱬ  [LATIN SMALL LETTER Z WITH DESCENDER]
                | 0xA763 // ꝣ  [LATIN SMALL LETTER VISIGOTHIC Z]
                | 0xFF5A // ｚ  [FULLWIDTH LATIN SMALL LETTER Z]
                => {
                    output[output_pos] = b'z' as u16;
                    output_pos += 1;
                }
                0x24B5 // ⒵  [PARENTHESIZED LATIN SMALL LETTER Z]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'z' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x2070 // ⁰  [SUPERSCRIPT ZERO]
                | 0x2080 // ₀  [SUBSCRIPT ZERO]
                | 0x24EA // ⓪  [CIRCLED DIGIT ZERO]
                | 0x24FF // ⓿  [NEGATIVE CIRCLED DIGIT ZERO]
                | 0xFF10 // ０  [FULLWIDTH DIGIT ZERO]
                => {
                    output[output_pos] = b'0' as u16;
                    output_pos += 1;
                }
                0x00B9 // ¹  [SUPERSCRIPT ONE]
                | 0x2081 // ₁  [SUBSCRIPT ONE]
                | 0x2460 // ①  [CIRCLED DIGIT ONE]
                | 0x24F5 // ⓵  [DOUBLE CIRCLED DIGIT ONE]
                | 0x2776 // ❶  [DINGBAT NEGATIVE CIRCLED DIGIT ONE]
                | 0x2780 // ➀  [DINGBAT CIRCLED SANS-SERIF DIGIT ONE]
                | 0x278A // ➊  [DINGBAT NEGATIVE CIRCLED SANS-SERIF DIGIT ONE]
                | 0xFF11 // １  [FULLWIDTH DIGIT ONE]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                }
                0x2488 // ⒈  [DIGIT ONE FULL STOP]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'.' as u16;
                    output_pos += 1;
                }
                0x2474 // ⑴  [PARENTHESIZED DIGIT ONE]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x00B2 // ²  [SUPERSCRIPT TWO]
                | 0x2082 // ₂  [SUBSCRIPT TWO]
                | 0x2461 // ②  [CIRCLED DIGIT TWO]
                | 0x24F6 // ⓶  [DOUBLE CIRCLED DIGIT TWO]
                | 0x2777 // ❷  [DINGBAT NEGATIVE CIRCLED DIGIT TWO]
                | 0x2781 // ➁  [DINGBAT CIRCLED SANS-SERIF DIGIT TWO]
                | 0x278B // ➋  [DINGBAT NEGATIVE CIRCLED SANS-SERIF DIGIT TWO]
                | 0xFF12 // ２  [FULLWIDTH DIGIT TWO]
                => {
                    output[output_pos] = b'2' as u16;
                    output_pos += 1;
                }
                0x2489 // ⒉  [DIGIT TWO FULL STOP]
                => {
                    output[output_pos] = b'2' as u16;
                    output_pos += 1;
                    output[output_pos] = b'.' as u16;
                    output_pos += 1;
                }
                0x2475 // ⑵  [PARENTHESIZED DIGIT TWO]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'2' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x00B3 // ³  [SUPERSCRIPT THREE]
                | 0x2083 // ₃  [SUBSCRIPT THREE]
                | 0x2462 // ③  [CIRCLED DIGIT THREE]
                | 0x24F7 // ⓷  [DOUBLE CIRCLED DIGIT THREE]
                | 0x2778 // ❸  [DINGBAT NEGATIVE CIRCLED DIGIT THREE]
                | 0x2782 // ➂  [DINGBAT CIRCLED SANS-SERIF DIGIT THREE]
                | 0x278C // ➌  [DINGBAT NEGATIVE CIRCLED SANS-SERIF DIGIT THREE]
                | 0xFF13 // ３  [FULLWIDTH DIGIT THREE]
                => {
                    output[output_pos] = b'3' as u16;
                    output_pos += 1;
                }
                0x248A // ⒊  [DIGIT THREE FULL STOP]
                => {
                    output[output_pos] = b'3' as u16;
                    output_pos += 1;
                    output[output_pos] = b'.' as u16;
                    output_pos += 1;
                }
                0x2476 // ⑶  [PARENTHESIZED DIGIT THREE]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'3' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x2074 // ⁴  [SUPERSCRIPT FOUR]
                | 0x2084 // ₄  [SUBSCRIPT FOUR]
                | 0x2463 // ④  [CIRCLED DIGIT FOUR]
                | 0x24F8 // ⓸  [DOUBLE CIRCLED DIGIT FOUR]
                | 0x2779 // ❹  [DINGBAT NEGATIVE CIRCLED DIGIT FOUR]
                | 0x2783 // ➃  [DINGBAT CIRCLED SANS-SERIF DIGIT FOUR]
                | 0x278D // ➍  [DINGBAT NEGATIVE CIRCLED SANS-SERIF DIGIT FOUR]
                | 0xFF14 // ４  [FULLWIDTH DIGIT FOUR]
                => {
                    output[output_pos] = b'4' as u16;
                    output_pos += 1;
                }
                0x248B // ⒋  [DIGIT FOUR FULL STOP]
                => {
                    output[output_pos] = b'4' as u16;
                    output_pos += 1;
                    output[output_pos] = b'.' as u16;
                    output_pos += 1;
                }
                0x2477 // ⑷  [PARENTHESIZED DIGIT FOUR]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'4' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x2075 // ⁵  [SUPERSCRIPT FIVE]
                | 0x2085 // ₅  [SUBSCRIPT FIVE]
                | 0x2464 // ⑤  [CIRCLED DIGIT FIVE]
                | 0x24F9 // ⓹  [DOUBLE CIRCLED DIGIT FIVE]
                | 0x277A // ❺  [DINGBAT NEGATIVE CIRCLED DIGIT FIVE]
                | 0x2784 // ➄  [DINGBAT CIRCLED SANS-SERIF DIGIT FIVE]
                | 0x278E // ➎  [DINGBAT NEGATIVE CIRCLED SANS-SERIF DIGIT FIVE]
                | 0xFF15 // ５  [FULLWIDTH DIGIT FIVE]
                => {
                    output[output_pos] = b'5' as u16;
                    output_pos += 1;
                }
                0x248C // ⒌  [DIGIT FIVE FULL STOP]
                => {
                    output[output_pos] = b'5' as u16;
                    output_pos += 1;
                    output[output_pos] = b'.' as u16;
                    output_pos += 1;
                }
                0x2478 // ⑸  [PARENTHESIZED DIGIT FIVE]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'5' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x2076 // ⁶  [SUPERSCRIPT SIX]
                | 0x2086 // ₆  [SUBSCRIPT SIX]
                | 0x2465 // ⑥  [CIRCLED DIGIT SIX]
                | 0x24FA // ⓺  [DOUBLE CIRCLED DIGIT SIX]
                | 0x277B // ❻  [DINGBAT NEGATIVE CIRCLED DIGIT SIX]
                | 0x2785 // ➅  [DINGBAT CIRCLED SANS-SERIF DIGIT SIX]
                | 0x278F // ➏  [DINGBAT NEGATIVE CIRCLED SANS-SERIF DIGIT SIX]
                | 0xFF16 // ６  [FULLWIDTH DIGIT SIX]
                => {
                    output[output_pos] = b'6' as u16;
                    output_pos += 1;
                }
                0x248D // ⒍  [DIGIT SIX FULL STOP]
                => {
                    output[output_pos] = b'6' as u16;
                    output_pos += 1;
                    output[output_pos] = b'.' as u16;
                    output_pos += 1;
                }
                0x2479 // ⑹  [PARENTHESIZED DIGIT SIX]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'6' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x2077 // ⁷  [SUPERSCRIPT SEVEN]
                | 0x2087 // ₇  [SUBSCRIPT SEVEN]
                | 0x2466 // ⑦  [CIRCLED DIGIT SEVEN]
                | 0x24FB // ⓻  [DOUBLE CIRCLED DIGIT SEVEN]
                | 0x277C // ❼  [DINGBAT NEGATIVE CIRCLED DIGIT SEVEN]
                | 0x2786 // ➆  [DINGBAT CIRCLED SANS-SERIF DIGIT SEVEN]
                | 0x2790 // ➐  [DINGBAT NEGATIVE CIRCLED SANS-SERIF DIGIT SEVEN]
                | 0xFF17 // ７  [FULLWIDTH DIGIT SEVEN]
                => {
                    output[output_pos] = b'7' as u16;
                    output_pos += 1;
                }
                0x248E // ⒎  [DIGIT SEVEN FULL STOP]
                => {
                    output[output_pos] = b'7' as u16;
                    output_pos += 1;
                    output[output_pos] = b'.' as u16;
                    output_pos += 1;
                }
                0x247A // ⑺  [PARENTHESIZED DIGIT SEVEN]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'7' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x2078 // ⁸  [SUPERSCRIPT EIGHT]
                | 0x2088 // ₈  [SUBSCRIPT EIGHT]
                | 0x2467 // ⑧  [CIRCLED DIGIT EIGHT]
                | 0x24FC // ⓼  [DOUBLE CIRCLED DIGIT EIGHT]
                | 0x277D // ❽  [DINGBAT NEGATIVE CIRCLED DIGIT EIGHT]
                | 0x2787 // ➇  [DINGBAT CIRCLED SANS-SERIF DIGIT EIGHT]
                | 0x2791 // ➑  [DINGBAT NEGATIVE CIRCLED SANS-SERIF DIGIT EIGHT]
                | 0xFF18 // ８  [FULLWIDTH DIGIT EIGHT]
                => {
                    output[output_pos] = b'8' as u16;
                    output_pos += 1;
                }
                0x248F // ⒏  [DIGIT EIGHT FULL STOP]
                => {
                    output[output_pos] = b'8' as u16;
                    output_pos += 1;
                    output[output_pos] = b'.' as u16;
                    output_pos += 1;
                }
                0x247B // ⑻  [PARENTHESIZED DIGIT EIGHT]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'8' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x2079 // ⁹  [SUPERSCRIPT NINE]
                | 0x2089 // ₉  [SUBSCRIPT NINE]
                | 0x2468 // ⑨  [CIRCLED DIGIT NINE]
                | 0x24FD // ⓽  [DOUBLE CIRCLED DIGIT NINE]
                | 0x277E // ❾  [DINGBAT NEGATIVE CIRCLED DIGIT NINE]
                | 0x2788 // ➈  [DINGBAT CIRCLED SANS-SERIF DIGIT NINE]
                | 0x2792 // ➒  [DINGBAT NEGATIVE CIRCLED SANS-SERIF DIGIT NINE]
                | 0xFF19 // ９  [FULLWIDTH DIGIT NINE]
                => {
                    output[output_pos] = b'9' as u16;
                    output_pos += 1;
                }
                0x2490 // ⒐  [DIGIT NINE FULL STOP]
                => {
                    output[output_pos] = b'9' as u16;
                    output_pos += 1;
                    output[output_pos] = b'.' as u16;
                    output_pos += 1;
                }
                0x247C // ⑼  [PARENTHESIZED DIGIT NINE]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'9' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x2469 // ⑩  [CIRCLED NUMBER TEN]
                | 0x24FE // ⓾  [DOUBLE CIRCLED NUMBER TEN]
                | 0x277F // ❿  [DINGBAT NEGATIVE CIRCLED NUMBER TEN]
                | 0x2789 // ➉  [DINGBAT CIRCLED SANS-SERIF NUMBER TEN]
                | 0x2793 // ➓  [DINGBAT NEGATIVE CIRCLED SANS-SERIF NUMBER TEN]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'0' as u16;
                    output_pos += 1;
                }
                0x2491 // ⒑  [NUMBER TEN FULL STOP]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'0' as u16;
                    output_pos += 1;
                    output[output_pos] = b'.' as u16;
                    output_pos += 1;
                }
                0x247D // ⑽  [PARENTHESIZED NUMBER TEN]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'0' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x246A // ⑪  [CIRCLED NUMBER ELEVEN]
                | 0x24EB // ⓫  [NEGATIVE CIRCLED NUMBER ELEVEN]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                }
                0x2492 // ⒒  [NUMBER ELEVEN FULL STOP]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'.' as u16;
                    output_pos += 1;
                }
                0x247E // ⑾  [PARENTHESIZED NUMBER ELEVEN]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x246B // ⑫  [CIRCLED NUMBER TWELVE]
                | 0x24EC // ⓬  [NEGATIVE CIRCLED NUMBER TWELVE]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'2' as u16;
                    output_pos += 1;
                }
                0x2493 // ⒓  [NUMBER TWELVE FULL STOP]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'2' as u16;
                    output_pos += 1;
                    output[output_pos] = b'.' as u16;
                    output_pos += 1;
                }
                0x247F // ⑿  [PARENTHESIZED NUMBER TWELVE]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'2' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x246C // ⑬  [CIRCLED NUMBER THIRTEEN]
                | 0x24ED // ⓭  [NEGATIVE CIRCLED NUMBER THIRTEEN]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'3' as u16;
                    output_pos += 1;
                }
                0x2494 // ⒔  [NUMBER THIRTEEN FULL STOP]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'3' as u16;
                    output_pos += 1;
                    output[output_pos] = b'.' as u16;
                    output_pos += 1;
                }
                0x2480 // ⒀  [PARENTHESIZED NUMBER THIRTEEN]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'3' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x246D // ⑭  [CIRCLED NUMBER FOURTEEN]
                | 0x24EE // ⓮  [NEGATIVE CIRCLED NUMBER FOURTEEN]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'4' as u16;
                    output_pos += 1;
                }
                0x2495 // ⒕  [NUMBER FOURTEEN FULL STOP]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'4' as u16;
                    output_pos += 1;
                    output[output_pos] = b'.' as u16;
                    output_pos += 1;
                }
                0x2481 // ⒁  [PARENTHESIZED NUMBER FOURTEEN]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'4' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x246E // ⑮  [CIRCLED NUMBER FIFTEEN]
                | 0x24EF // ⓯  [NEGATIVE CIRCLED NUMBER FIFTEEN]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'5' as u16;
                    output_pos += 1;
                }
                0x2496 // ⒖  [NUMBER FIFTEEN FULL STOP]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'5' as u16;
                    output_pos += 1;
                    output[output_pos] = b'.' as u16;
                    output_pos += 1;
                }
                0x2482 // ⒂  [PARENTHESIZED NUMBER FIFTEEN]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'5' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x246F // ⑯  [CIRCLED NUMBER SIXTEEN]
                | 0x24F0 // ⓰  [NEGATIVE CIRCLED NUMBER SIXTEEN]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'6' as u16;
                    output_pos += 1;
                }
                0x2497 // ⒗  [NUMBER SIXTEEN FULL STOP]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'6' as u16;
                    output_pos += 1;
                    output[output_pos] = b'.' as u16;
                    output_pos += 1;
                }
                0x2483 // ⒃  [PARENTHESIZED NUMBER SIXTEEN]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'6' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x2470 // ⑰  [CIRCLED NUMBER SEVENTEEN]
                | 0x24F1 // ⓱  [NEGATIVE CIRCLED NUMBER SEVENTEEN]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'7' as u16;
                    output_pos += 1;
                }
                0x2498 // ⒘  [NUMBER SEVENTEEN FULL STOP]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'7' as u16;
                    output_pos += 1;
                    output[output_pos] = b'.' as u16;
                    output_pos += 1;
                }
                0x2484 // ⒄  [PARENTHESIZED NUMBER SEVENTEEN]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'7' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x2471 // ⑱  [CIRCLED NUMBER EIGHTEEN]
                | 0x24F2 // ⓲  [NEGATIVE CIRCLED NUMBER EIGHTEEN]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'8' as u16;
                    output_pos += 1;
                }
                0x2499 // ⒙  [NUMBER EIGHTEEN FULL STOP]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'8' as u16;
                    output_pos += 1;
                    output[output_pos] = b'.' as u16;
                    output_pos += 1;
                }
                0x2485 // ⒅  [PARENTHESIZED NUMBER EIGHTEEN]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'8' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x2472 // ⑲  [CIRCLED NUMBER NINETEEN]
                | 0x24F3 // ⓳  [NEGATIVE CIRCLED NUMBER NINETEEN]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'9' as u16;
                    output_pos += 1;
                }
                0x249A // ⒚  [NUMBER NINETEEN FULL STOP]
                => {
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'9' as u16;
                    output_pos += 1;
                    output[output_pos] = b'.' as u16;
                    output_pos += 1;
                }
                0x2486 // ⒆  [PARENTHESIZED NUMBER NINETEEN]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'1' as u16;
                    output_pos += 1;
                    output[output_pos] = b'9' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x2473 // ⑳  [CIRCLED NUMBER TWENTY]
                | 0x24F4 // ⓴  [NEGATIVE CIRCLED NUMBER TWENTY]
                => {
                    output[output_pos] = b'2' as u16;
                    output_pos += 1;
                    output[output_pos] = b'0' as u16;
                    output_pos += 1;
                }
                0x249B // ⒛  [NUMBER TWENTY FULL STOP]
                => {
                    output[output_pos] = b'2' as u16;
                    output_pos += 1;
                    output[output_pos] = b'0' as u16;
                    output_pos += 1;
                    output[output_pos] = b'.' as u16;
                    output_pos += 1;
                }
                0x2487 // ⒇  [PARENTHESIZED NUMBER TWENTY]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'2' as u16;
                    output_pos += 1;
                    output[output_pos] = b'0' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x00AB // «  [LEFT-POINTING DOUBLE ANGLE QUOTATION MARK]
                | 0x00BB // »  [RIGHT-POINTING DOUBLE ANGLE QUOTATION MARK]
                | 0x201C // “  [LEFT DOUBLE QUOTATION MARK]
                | 0x201D // ”  [RIGHT DOUBLE QUOTATION MARK]
                | 0x201E // „  [DOUBLE LOW-9 QUOTATION MARK]
                | 0x2033 // ″  [DOUBLE PRIME]
                | 0x2036 // ‶  [REVERSED DOUBLE PRIME]
                | 0x275D // ❝  [HEAVY DOUBLE TURNED COMMA QUOTATION MARK ORNAMENT]
                | 0x275E // ❞  [HEAVY DOUBLE COMMA QUOTATION MARK ORNAMENT]
                | 0x276E // ❮  [HEAVY LEFT-POINTING ANGLE QUOTATION MARK ORNAMENT]
                | 0x276F // ❯  [HEAVY RIGHT-POINTING ANGLE QUOTATION MARK ORNAMENT]
                | 0xFF02 // ＂  [FULLWIDTH QUOTATION MARK]
                => {
                    output[output_pos] = b'"' as u16;
                    output_pos += 1;
                }
                0x2018 // ‘  [LEFT SINGLE QUOTATION MARK]
                | 0x2019 // ’  [RIGHT SINGLE QUOTATION MARK]
                | 0x201A // ‚  [SINGLE LOW-9 QUOTATION MARK]
                | 0x201B // ‛  [SINGLE HIGH-REVERSED-9 QUOTATION MARK]
                | 0x2032 // ′  [PRIME]
                | 0x2035 // ‵  [REVERSED PRIME]
                | 0x2039 // ‹  [SINGLE LEFT-POINTING ANGLE QUOTATION MARK]
                | 0x203A // ›  [SINGLE RIGHT-POINTING ANGLE QUOTATION MARK]
                | 0x275B // ❛  [HEAVY SINGLE TURNED COMMA QUOTATION MARK ORNAMENT]
                | 0x275C // ❜  [HEAVY SINGLE COMMA QUOTATION MARK ORNAMENT]
                | 0xFF07 // ＇  [FULLWIDTH APOSTROPHE]
                => {
                    output[output_pos] = 0x0027;
                    output_pos += 1;
                }
                0x2010 // ‐  [HYPHEN]
                | 0x2011 // ‑  [NON-BREAKING HYPHEN]
                | 0x2012 // ‒  [FIGURE DASH]
                | 0x2013 // –  [EN DASH]
                | 0x2014 // —  [EM DASH]
                | 0x207B // ⁻  [SUPERSCRIPT MINUS]
                | 0x208B // ₋  [SUBSCRIPT MINUS]
                | 0xFF0D // －  [FULLWIDTH HYPHEN-MINUS]
                => {
                    output[output_pos] = b'-' as u16;
                    output_pos += 1;
                }
                0x2045 // ⁅  [LEFT SQUARE BRACKET WITH QUILL]
                | 0x2772 // ❲  [LIGHT LEFT TORTOISE SHELL BRACKET ORNAMENT]
                | 0xFF3B // ［  [FULLWIDTH LEFT SQUARE BRACKET]
                => {
                    output[output_pos] = b'[' as u16;
                    output_pos += 1;
                }
                0x2046 // ⁆  [RIGHT SQUARE BRACKET WITH QUILL]
                | 0x2773 // ❳  [LIGHT RIGHT TORTOISE SHELL BRACKET ORNAMENT]
                | 0xFF3D // ］  [FULLWIDTH RIGHT SQUARE BRACKET]
                => {
                    output[output_pos] = b']' as u16;
                    output_pos += 1;
                }
                0x207D // ⁽  [SUPERSCRIPT LEFT PARENTHESIS]
                | 0x208D // ₍  [SUBSCRIPT LEFT PARENTHESIS]
                | 0x2768 // ❨  [MEDIUM LEFT PARENTHESIS ORNAMENT]
                | 0x276A // ❪  [MEDIUM FLATTENED LEFT PARENTHESIS ORNAMENT]
                | 0xFF08 // （  [FULLWIDTH LEFT PARENTHESIS]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                }
                0x2E28 // ⸨  [LEFT DOUBLE PARENTHESIS]
                => {
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                    output[output_pos] = b'(' as u16;
                    output_pos += 1;
                }
                0x207E // ⁾  [SUPERSCRIPT RIGHT PARENTHESIS]
                | 0x208E // ₎  [SUBSCRIPT RIGHT PARENTHESIS]
                | 0x2769 // ❩  [MEDIUM RIGHT PARENTHESIS ORNAMENT]
                | 0x276B // ❫  [MEDIUM FLATTENED RIGHT PARENTHESIS ORNAMENT]
                | 0xFF09 // ）  [FULLWIDTH RIGHT PARENTHESIS]
                => {
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x2E29 // ⸩  [RIGHT DOUBLE PARENTHESIS]
                => {
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                    output[output_pos] = b')' as u16;
                    output_pos += 1;
                }
                0x276C // ❬  [MEDIUM LEFT-POINTING ANGLE BRACKET ORNAMENT]
                | 0x2770 // ❰  [HEAVY LEFT-POINTING ANGLE BRACKET ORNAMENT]
                | 0xFF1C // ＜  [FULLWIDTH LESS-THAN SIGN]
                => {
                    output[output_pos] = b'<' as u16;
                    output_pos += 1;
                }
                0x276D // ❭  [MEDIUM RIGHT-POINTING ANGLE BRACKET ORNAMENT]
                | 0x2771 // ❱  [HEAVY RIGHT-POINTING ANGLE BRACKET ORNAMENT]
                | 0xFF1E // ＞  [FULLWIDTH GREATER-THAN SIGN]
                => {
                    output[output_pos] = b'>' as u16;
                    output_pos += 1;
                }
                0x2774 // ❴  [MEDIUM LEFT CURLY BRACKET ORNAMENT]
                | 0xFF5B // ｛  [FULLWIDTH LEFT CURLY BRACKET]
                => {
                    output[output_pos] = b'{' as u16;
                    output_pos += 1;
                }
                0x2775 // ❵  [MEDIUM RIGHT CURLY BRACKET ORNAMENT]
                | 0xFF5D // ｝  [FULLWIDTH RIGHT CURLY BRACKET]
                => {
                    output[output_pos] = b'}' as u16;
                    output_pos += 1;
                }
                0x207A // ⁺  [SUPERSCRIPT PLUS SIGN]
                | 0x208A // ₊  [SUBSCRIPT PLUS SIGN]
                | 0xFF0B // ＋  [FULLWIDTH PLUS SIGN]
                => {
                    output[output_pos] = b'+' as u16;
                    output_pos += 1;
                }
                0x207C // ⁼  [SUPERSCRIPT EQUALS SIGN]
                | 0x208C // ₌  [SUBSCRIPT EQUALS SIGN]
                | 0xFF1D // ＝  [FULLWIDTH EQUALS SIGN]
                => {
                    output[output_pos] = b'=' as u16;
                    output_pos += 1;
                }
                0xFF01 // ！  [FULLWIDTH EXCLAMATION MARK]
                => {
                    output[output_pos] = b'!' as u16;
                    output_pos += 1;
                }
                0x203C // ‼  [DOUBLE EXCLAMATION MARK]
                => {
                    output[output_pos] = b'!' as u16;
                    output_pos += 1;
                    output[output_pos] = b'!' as u16;
                    output_pos += 1;
                }
                0x2049 // ⁉  [EXCLAMATION QUESTION MARK]
                => {
                    output[output_pos] = b'!' as u16;
                    output_pos += 1;
                    output[output_pos] = b'?' as u16;
                    output_pos += 1;
                }
                0xFF03 // ＃  [FULLWIDTH NUMBER SIGN]
                => {
                    output[output_pos] = b'#' as u16;
                    output_pos += 1;
                }
                0xFF04 // ＄  [FULLWIDTH DOLLAR SIGN]
                => {
                    output[output_pos] = b'$' as u16;
                    output_pos += 1;
                }
                0x2052 // ⁒  [COMMERCIAL MINUS SIGN]
                | 0xFF05 // ％  [FULLWIDTH PERCENT SIGN]
                => {
                    output[output_pos] = b'%' as u16;
                    output_pos += 1;
                }
                0xFF06 // ＆  [FULLWIDTH AMPERSAND]
                => {
                    output[output_pos] = b'&' as u16;
                    output_pos += 1;
                }
                0x204E // ⁎  [LOW ASTERISK]
                | 0xFF0A // ＊  [FULLWIDTH ASTERISK]
                => {
                    output[output_pos] = b'*' as u16;
                    output_pos += 1;
                }
                0xFF0C // ，  [FULLWIDTH COMMA]
                => {
                    output[output_pos] = b',' as u16;
                    output_pos += 1;
                }
                0xFF0E // ．  [FULLWIDTH FULL STOP]
                => {
                    output[output_pos] = b'.' as u16;
                    output_pos += 1;
                }
                0x2044 // ⁄  [FRACTION SLASH]
                | 0xFF0F // ／  [FULLWIDTH SOLIDUS]
                => {
                    output[output_pos] = b'/' as u16;
                    output_pos += 1;
                }
                0xFF1A // ：  [FULLWIDTH COLON]
                => {
                    output[output_pos] = b':' as u16;
                    output_pos += 1;
                }
                0x204F // ⁏  [REVERSED SEMICOLON]
                | 0xFF1B // ；  [FULLWIDTH SEMICOLON]
                => {
                    output[output_pos] = b';' as u16;
                    output_pos += 1;
                }
                0xFF1F // ？  [FULLWIDTH QUESTION MARK]
                => {
                    output[output_pos] = b'?' as u16;
                    output_pos += 1;
                }
                0x2047 // ⁇  [DOUBLE QUESTION MARK]
                => {
                    output[output_pos] = b'?' as u16;
                    output_pos += 1;
                    output[output_pos] = b'?' as u16;
                    output_pos += 1;
                }
                0x2048 // ⁈  [QUESTION EXCLAMATION MARK]
                => {
                    output[output_pos] = b'?' as u16;
                    output_pos += 1;
                    output[output_pos] = b'!' as u16;
                    output_pos += 1;
                }
                0xFF20 // ＠  [FULLWIDTH COMMERCIAL AT]
                => {
                    output[output_pos] = b'@' as u16;
                    output_pos += 1;
                }
                0xFF3C // ＼  [FULLWIDTH REVERSE SOLIDUS]
                => {
                    output[output_pos] = 0x005C;
                    output_pos += 1;
                }
                0x2038 // ‸  [CARET]
                | 0xFF3E // ＾  [FULLWIDTH CIRCUMFLEX ACCENT]
                => {
                    output[output_pos] = b'^' as u16;
                    output_pos += 1;
                }
                0xFF3F // ＿  [FULLWIDTH LOW LINE]
                => {
                    output[output_pos] = b'_' as u16;
                    output_pos += 1;
                }
                0x2053 // ⁓  [SWUNG DASH]
                | 0xFF5E // ～  [FULLWIDTH TILDE]
                => {
                    output[output_pos] = b'~' as u16;
                    output_pos += 1;
                }
                _ => {
                    output[output_pos] = c;
                    output_pos += 1;
                }
            }
            // END GENERATED by tools/translate/ascii_folding_filter.py
        }
    }
    output_pos
}
