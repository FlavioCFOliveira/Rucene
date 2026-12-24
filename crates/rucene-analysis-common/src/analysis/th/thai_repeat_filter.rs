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

//! A `TokenFilter` that handles Thai Maiyamok, ported from
//! `org.apache.lucene.analysis.th.ThaiRepeatFilter` (since Lucene 10.6.0).

use rucene::analysis::{
    AttributeHandle, CharTermAttribute, OffsetAttribute, PositionIncrementAttribute, TokenFilter,
    TokenFilterLogic, TokenStream,
};
use rucene::error::Result;
use rucene::util::attribute::{AttributeSource, CapturedState};

/// Thai Maiyamok character (U+0E46).
///
/// Equivalent to `ThaiRepeatFilter.MAIYAMOK`.
pub const MAIYAMOK: u16 = 0x0E46;

/// The body of [`ThaiRepeatFilter`]: what Lucene's `ThaiRepeatFilter` adds to
/// `TokenFilter`.
#[derive(Debug)]
pub struct ThaiRepeatFilterLogic {
    term_att: AttributeHandle<dyn CharTermAttribute>,
    offset_att: AttributeHandle<dyn OffsetAttribute>,
    pos_inc_att: AttributeHandle<dyn PositionIncrementAttribute>,
    /// `lastTerm`: the last term without its marks, empty for none.
    last_term: Vec<u16>,
    /// The offsets of the pending copies: `repeatStarts` and `repeatEnds`.
    repeats: Vec<(i32, i32)>,
    /// `repeatIndex`: the next pending copy. `pendingRepeats` is what is left
    /// of `repeats` from it.
    repeat_index: usize,
    saved_state: Option<CapturedState>,
}

impl ThaiRepeatFilterLogic {
    /// Queues `count` copies of the last term, one per mark: the copy of mark
    /// `i` covers it, from `first_start + i`, clamped to the token's end
    /// offset `orig_end`, where the last copy ends.
    fn queue_repeats(
        &mut self,
        source: &AttributeSource,
        count: usize,
        first_start: i32,
        orig_end: i32,
    ) {
        self.repeats.clear();
        for i in 0..count {
            let s = orig_end.min(first_start + i as i32);
            let e = if i == count - 1 {
                orig_end
            } else {
                orig_end.min(s + 1)
            };
            self.repeats.push((s, e));
        }
        self.saved_state = source.capture_state();
        self.repeat_index = 0;
    }
}

impl TokenFilterLogic for ThaiRepeatFilterLogic {
    /// Equivalent to `ThaiRepeatFilter.incrementToken()`.
    fn increment_token(
        &mut self,
        source: &mut AttributeSource,
        input: &mut dyn TokenStream,
    ) -> Result<bool> {
        if let Some(&(start, end)) = self.repeats.get(self.repeat_index) {
            if let Some(state) = &self.saved_state {
                source.restore_state(state)?;
            }
            self.term_att
                .borrow_mut()
                .copy_buffer(&self.last_term, 0, self.last_term.len());
            self.pos_inc_att.borrow_mut().set_position_increment(1);
            self.offset_att.borrow_mut().set_offset(start, end);
            self.repeat_index += 1;
            return Ok(true);
        }

        while input.increment_token()? {
            let mut term_att = self.term_att.borrow_mut();
            let len = term_att.length();
            let maiyamok_count = term_att.buffer()[..len]
                .iter()
                .rev()
                .take_while(|&&c| c == MAIYAMOK)
                .count();

            if maiyamok_count == 0 {
                // Normal token without Maiyamok
                self.last_term.clear();
                self.last_term.extend_from_slice(&term_att.buffer()[..len]);
                return Ok(true);
            }

            // Case 1: Token consists entirely of Maiyamok characters
            if maiyamok_count == len {
                if self.last_term.is_empty() {
                    // No preceding token (dangling Maiyamok at stream start); discard
                    continue;
                }
                term_att.copy_buffer(&self.last_term, 0, self.last_term.len());
                drop(term_att);
                if len > 1 {
                    let (orig_start, orig_end) = self.offsets();
                    let first_end = orig_end.min(orig_start + 1);
                    self.offset_att
                        .borrow_mut()
                        .set_offset(orig_start, first_end);
                    self.queue_repeats(source, len - 1, orig_start + 1, orig_end);
                }
                return Ok(true);
            }

            // Case 2: Token has trailing Maiyamok attached
            let base_len = len - maiyamok_count;
            term_att.set_length(base_len);
            self.last_term.clear();
            self.last_term
                .extend_from_slice(&term_att.buffer()[..base_len]);
            drop(term_att);

            let (orig_start, orig_end) = self.offsets();
            let base_end = orig_start.max(orig_end - maiyamok_count as i32);
            self.offset_att
                .borrow_mut()
                .set_offset(orig_start, base_end);
            self.queue_repeats(source, maiyamok_count, base_end, orig_end);
            return Ok(true);
        }
        Ok(false)
    }

    /// Equivalent to `ThaiRepeatFilter.reset()`.
    fn reset(&mut self, _source: &mut AttributeSource, input: &mut dyn TokenStream) -> Result<()> {
        input.reset()?;
        self.last_term.clear();
        self.repeats.clear();
        self.repeat_index = 0;
        self.saved_state = None;
        Ok(())
    }
}

impl ThaiRepeatFilterLogic {
    /// The start and end offset of the current token.
    fn offsets(&self) -> (i32, i32) {
        let offset_att = self.offset_att.borrow();
        (offset_att.start_offset(), offset_att.end_offset())
    }
}

/// A `TokenFilter` that handles Thai Maiyamok (U+0E46), which denotes word
/// repetition (reduplication).
///
/// When a standalone Maiyamok token is encountered, it is replaced with the
/// preceding term. When a token with trailing Maiyamok is encountered,
/// trailing Maiyamok characters are stripped and duplicate token(s) are
/// emitted.
///
/// Equivalent to `org.apache.lucene.analysis.th.ThaiRepeatFilter`.
pub type ThaiRepeatFilter = TokenFilter<ThaiRepeatFilterLogic>;

/// Creates a new ThaiRepeatFilter.
///
/// Equivalent to `ThaiRepeatFilter(TokenStream)`, whose attribute fields add
/// the `CharTermAttribute`, the `OffsetAttribute` and the
/// `PositionIncrementAttribute`.
///
/// # Errors
///
/// What the stream's attribute factory raises for an interface it cannot
/// implement, as Java's `addAttribute` throws.
pub fn new_thai_repeat_filter(input: Box<dyn TokenStream>) -> Result<ThaiRepeatFilter> {
    TokenFilter::with_logic(input, |source: &mut AttributeSource| {
        Ok(ThaiRepeatFilterLogic {
            term_att: AttributeHandle::add(source)?,
            offset_att: AttributeHandle::add(source)?,
            pos_inc_att: AttributeHandle::add(source)?,
            last_term: Vec::new(),
            repeats: Vec::with_capacity(4),
            repeat_index: 0,
            saved_state: None,
        })
    })
}
