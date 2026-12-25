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

//! A `CharFilter` that normalizes Thai text before tokenization, ported from
//! `org.apache.lucene.analysis.th.ThaiCharFilter` (since Lucene 10.6.0).

use rucene::analysis::{CharFilter, CharReader};
use rucene::error::Result;

use crate::analysis::charfilter::base_char_filter::BaseCharFilter;

/// A `CharFilter` that normalizes Thai text at the character stream level
/// before tokenization.
///
/// Applying normalization before tokenization is critical for Thai, because
/// typographic anomalies (such as two consecutive Sara E characters instead
/// of Sara Ae, or zero-width characters) prevent the dictionary-based
/// `BreakIterator` from locating word boundaries, causing multiple adjacent
/// words to be mistakenly merged into one token.
///
/// Normalizations performed:
///
/// * Removes Zero-Width characters (U+200B ZWSP, U+200C ZWNJ, U+200D ZWJ,
///   U+FEFF BOM)
/// * Replaces double Sara E (U+0E40 U+0E40) with Sara Ae (U+0E41)
/// * Recomposes decomposed Sara Am (U+0E4D + U+0E32 to U+0E33, and U+0E4D +
///   tone + U+0E32 to tone + U+0E33)
/// * Deduplicates consecutive repeated diacritics / tone marks
/// * Reorders misplaced tone mark before an above/below vowel to canonical
///   order
/// * Replaces Lakkhangyao (U+0E45) with Sara Aa (U+0E32) unless preceded by
///   Ru (U+0E24) or Lu (U+0E26)
///
/// All character deletions and contractions correctly update the character
/// offset map using [`BaseCharFilter::add_off_correct_map`].
///
/// Equivalent to `org.apache.lucene.analysis.th.ThaiCharFilter`, which
/// extends `BaseCharFilter`: the base is the [`BaseCharFilter`] this filter
/// holds.
#[derive(Debug)]
pub struct ThaiCharFilter {
    base: BaseCharFilter,
    input_buffer: [u16; 8],
    in_buf_len: usize,
    eof: bool,
    output_off: i32,
    cumulative_diff: i32,
    prev_char: u16,
    /// The second unit of a two-unit result, `0` for none.
    pending_output_char: u16,
}

impl ThaiCharFilter {
    /// Creates a new ThaiCharFilter wrapping the given reader.
    ///
    /// Equivalent to `ThaiCharFilter(Reader)`.
    pub fn new(input: Box<dyn CharReader>) -> Self {
        Self {
            base: BaseCharFilter::new(input),
            input_buffer: [0; 8],
            in_buf_len: 0,
            eof: false,
            output_off: 0,
            cumulative_diff: 0,
            prev_char: 0,
            pending_output_char: 0,
        }
    }

    /// Reads one unit: the next normalized code unit, or `-1` at the end.
    ///
    /// Equivalent to `ThaiCharFilter.read()`.
    ///
    /// # Errors
    ///
    /// What the input raises.
    pub fn read_char(&mut self) -> Result<i32> {
        if self.pending_output_char != 0 {
            let c = self.pending_output_char;
            self.pending_output_char = 0;
            return Ok(self.emit(c));
        }

        loop {
            self.fill_buffer()?;

            if self.in_buf_len == 0 {
                return Ok(-1);
            }

            let mut c0 = self.input_buffer[0];

            // 1. Zero-width character removal (U+200B, U+200C, U+200D, U+FEFF)
            // 2. Deduplicate consecutive identical diacritics / tone marks
            if matches!(c0, 0x200B | 0x200C | 0x200D | 0xFEFF)
                || (is_thai_diacritic(c0) && c0 == self.prev_char)
            {
                self.shift_buffer(1);
                self.contract(0);
                continue;
            }

            // 3. Double Sara E
            if c0 == 0x0E40 && self.in_buf_len >= 2 && self.input_buffer[1] == 0x0E40 {
                self.shift_buffer(2);
                self.contract(1);
                return Ok(self.emit(0x0E41));
            }

            // 4. Sara Am recomposition
            if c0 == 0x0E4D {
                // Subcase 4A: Nikhahit + Sara Aa
                if self.in_buf_len >= 2 && self.input_buffer[1] == 0x0E32 {
                    self.shift_buffer(2);
                    self.contract(1);
                    return Ok(self.emit(0x0E33));
                }
                // Subcase 4B: Nikhahit + Tone + Sara Aa
                if self.in_buf_len >= 3
                    && is_thai_tone(self.input_buffer[1])
                    && self.input_buffer[2] == 0x0E32
                {
                    let tone = self.input_buffer[1];
                    self.shift_buffer(3);
                    self.pending_output_char = 0x0E33;
                    self.contract(2);
                    return Ok(self.emit(tone));
                }
            }

            // 5. Misplaced tone mark before above/below vowel: swap to canonical order
            if is_thai_tone(c0)
                && self.in_buf_len >= 2
                && is_thai_above_below_vowel(self.input_buffer[1])
            {
                self.input_buffer.swap(0, 1);
                // Continue loop to process the swapped vowel at index 0
                continue;
            }

            // 6. Lakkhangyao (U+0E45) -> Sara Aa (U+0E32) unless preceded by Ru or Lu
            if c0 == 0x0E45 && self.prev_char != 0x0E24 && self.prev_char != 0x0E26 {
                c0 = 0x0E32;
            }

            // Default: emit character c0
            self.shift_buffer(1);
            return Ok(self.emit(c0));
        }
    }

    /// Records `c` as the unit this filter returns: `prevChar = c;
    /// outputOff++; return c`.
    fn emit(&mut self, c: u16) -> i32 {
        self.prev_char = c;
        self.output_off += 1;
        i32::from(c)
    }

    /// Records the removal of one input unit, effective `ahead` units past
    /// the output offset: `cumulativeDiff++; addOffCorrectMap(outputOff +
    /// ahead, cumulativeDiff)`.
    fn contract(&mut self, ahead: i32) {
        self.cumulative_diff += 1;
        self.base
            .add_off_correct_map(self.output_off + ahead, self.cumulative_diff);
    }

    /// Equivalent to the private `fillBuffer()`: reads ahead up to four units.
    fn fill_buffer(&mut self) -> Result<()> {
        while !self.eof && self.in_buf_len < 4 {
            let mut one = [0u16; 1];
            if self.base.input_mut().read(&mut one)? == 0 {
                self.eof = true;
                break;
            }
            self.input_buffer[self.in_buf_len] = one[0];
            self.in_buf_len += 1;
        }
        Ok(())
    }

    /// Equivalent to the private `shiftBuffer(int)`.
    fn shift_buffer(&mut self, count: usize) {
        self.input_buffer.copy_within(count..self.in_buf_len, 0);
        self.in_buf_len -= count;
    }
}

/// Equivalent to the private `isThaiDiacritic(char)`.
fn is_thai_diacritic(c: u16) -> bool {
    matches!(c, 0x0E31 | 0x0E34..=0x0E3A | 0x0E47..=0x0E4E)
}

/// Equivalent to the private `isThaiTone(char)`: the tone marks and
/// Thanthakhat (U+0E4C).
fn is_thai_tone(c: u16) -> bool {
    matches!(c, 0x0E48..=0x0E4C)
}

/// Equivalent to the private `isThaiAboveBelowVowel(char)`.
fn is_thai_above_below_vowel(c: u16) -> bool {
    matches!(c, 0x0E31 | 0x0E34..=0x0E3A | 0x0E47)
}

impl CharReader for ThaiCharFilter {
    /// Equivalent to `ThaiCharFilter.read(char[], int, int)`: one
    /// [`read_char`](ThaiCharFilter::read_char) per unit, until the end of the
    /// input.
    fn read(&mut self, buf: &mut [u16]) -> Result<usize> {
        let mut num_read = 0;
        for slot in buf.iter_mut() {
            let c = self.read_char()?;
            if c == -1 {
                break;
            }
            *slot = c as u16;
            num_read += 1;
        }
        Ok(num_read)
    }

    /// Equivalent to the inherited `CharFilter.close()`, which closes the
    /// input.
    fn close(&mut self) -> Result<()> {
        self.base.input_mut().close()
    }

    fn as_char_filter(&self) -> Option<&dyn CharFilter> {
        Some(self)
    }
}

impl CharFilter for ThaiCharFilter {
    /// Equivalent to the inherited `BaseCharFilter.correct(int)`.
    fn correct(&self, current_off: i32) -> i32 {
        self.base.correct(current_off)
    }

    fn input(&self) -> &dyn CharReader {
        self.base.input()
    }

    fn input_mut(&mut self) -> &mut dyn CharReader {
        self.base.input_mut()
    }
}
