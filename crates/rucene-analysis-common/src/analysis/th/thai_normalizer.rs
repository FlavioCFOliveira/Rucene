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

//! Normalizer for Thai, ported from
//! `org.apache.lucene.analysis.th.ThaiNormalizer` (since Lucene 10.6.0).

use crate::analysis::util::stemmer_util::StemmerUtil;

/// Normalizer for Thai.
///
/// Normalizes Thai text to handle common orthographic variations, typos, and
/// encoding anomalies:
///
/// * Removes zero-width characters (ZWSP U+200B, ZWNJ U+200C).
/// * Replaces double Sara E (U+0E40 U+0E40) with Sara Ae (U+0E41).
/// * Recomposes decomposed Sara Am (Nikhahit U+0E4D + optional tone mark +
///   Sara Aa U+0E32) into canonical Sara Am (U+0E33).
/// * Normalizes Lakkhangyao (U+0E45) to Sara Aa (U+0E32) unless preceded by Ru
///   (U+0E24) or Lu (U+0E26).
/// * Reorders misplaced tone marks (U+0E48-U+0E4B) or Thanthakhat (U+0E4C)
///   with above/below vowels (U+0E31, U+0E34-U+0E3A, U+0E47) to canonical
///   Unicode order (vowel before tone mark).
/// * Reorders follow vowels (e.g. Sara Aa U+0E32, Sara Am U+0E33) and
///   misplaced trailing tone marks.
/// * Deduplicates repeated vowels, tone marks, and diacritics.
/// * Removes dangling combining marks at the start of a token.
///
/// Equivalent to `org.apache.lucene.analysis.th.ThaiNormalizer`. The term it
/// normalizes is the `char[]` of Java, UTF-16 units.
#[derive(Debug, Default, Clone, Copy)]
pub struct ThaiNormalizer;

impl ThaiNormalizer {
    /// Equivalent to the implicit `ThaiNormalizer()`.
    pub fn new() -> Self {
        Self
    }

    /// Normalize an input buffer of Thai text.
    ///
    /// * `s`: input buffer
    /// * `len`: length of input buffer
    /// * returns: length of input buffer after normalization
    ///
    /// Equivalent to `normalize(char[], int)`.
    pub fn normalize(&self, s: &mut [u16], len: usize) -> usize {
        let mut len = len;
        if len == 0 {
            return 0;
        }

        // Step 1: Remove zero-width characters
        let mut i = 0;
        while i < len {
            if s[i] == 0x200B || s[i] == 0x200C {
                len = StemmerUtil::delete(s, i, len);
            } else {
                i += 1;
            }
        }

        // Remove leading dangling non-base marks at token start
        while len > 0 && is_dangling_mark(s[0]) {
            len = StemmerUtil::delete(s, 0, len);
        }

        // Step 2: Handle compositions (Double Sara E -> Sara Ae, Sara Am recomposition,
        // Lakkhangyao)
        let mut i = 0;
        while i < len {
            let c = s[i];
            if c == 0x0E40 && i + 1 < len && s[i + 1] == 0x0E40 {
                // Double Sara E -> Sara Ae
                s[i] = 0x0E41;
                len = StemmerUtil::delete(s, i + 1, len);
            } else if c == 0x0E4D && i + 1 < len && s[i + 1] == 0x0E32 {
                // Nikhahit + Sara Aa -> Sara Am
                s[i] = 0x0E33;
                len = StemmerUtil::delete(s, i + 1, len);
            } else if c == 0x0E4D && i + 2 < len && is_tone_mark(s[i + 1]) && s[i + 2] == 0x0E32 {
                // Nikhahit + Tone + Sara Aa -> Tone + Sara Am
                s[i] = s[i + 1];
                s[i + 1] = 0x0E33;
                len = StemmerUtil::delete(s, i + 2, len);
            } else if is_tone_mark(c) && i + 2 < len && s[i + 1] == 0x0E4D && s[i + 2] == 0x0E32 {
                // Tone mark + Nikhahit + Sara Aa -> Tone + Sara Am
                s[i + 1] = 0x0E33;
                len = StemmerUtil::delete(s, i + 2, len);
            } else if c == 0x0E45 && (i == 0 || (s[i - 1] != 0x0E24 && s[i - 1] != 0x0E26)) {
                // Lakkhangyao -> Sara Aa unless preceded by Ru or Lu
                s[i] = 0x0E32;
            }
            i += 1;
        }

        // Step 3: Canonical reordering
        // Standard order: Consonant -> Above/Below Vowel -> Tone mark / Thanthakhat
        // Also: Follow vowel (Sara Aa / Sara Am) + Tone mark -> Tone mark + Follow vowel
        let mut changed = true;
        while changed {
            changed = false;
            for i in 1..len {
                let (a, b) = (s[i - 1], s[i]);
                // Tone mark / Thanthakhat followed by Above/Below Vowel, or
                // follow vowel followed by Tone mark (e.g., Sara Am + Tone -> Tone + Sara Am)
                if (is_tone_mark_or_thanthakhat(a) && is_above_or_below_vowel(b))
                    || (is_follow_vowel(a) && is_tone_mark(b))
                {
                    s.swap(i - 1, i);
                    changed = true;
                }
            }
        }

        // Step 4: Deduplicate repeated vowels, tone marks, and diacritics
        let mut i = 0;
        while i + 1 < len {
            if is_deduplicable(s[i]) && s[i] == s[i + 1] {
                // Identical consecutive combining mark or vowel
                len = StemmerUtil::delete(s, i + 1, len);
            } else if is_tone_mark(s[i]) && is_tone_mark(s[i + 1]) {
                // If two different consecutive tone marks appear, keep the last one
                len = StemmerUtil::delete(s, i, len);
            } else {
                i += 1;
            }
        }

        len
    }
}

/// Equivalent to the private `isToneMark(char)`.
fn is_tone_mark(c: u16) -> bool {
    matches!(c, 0x0E48..=0x0E4B)
}

/// Equivalent to the private `isToneMarkOrThanthakhat(char)`.
fn is_tone_mark_or_thanthakhat(c: u16) -> bool {
    is_tone_mark(c) || c == 0x0E4C
}

/// Equivalent to the private `isAboveOrBelowVowel(char)`.
fn is_above_or_below_vowel(c: u16) -> bool {
    matches!(c, 0x0E31 | 0x0E34..=0x0E3A | 0x0E47)
}

/// Equivalent to the private `isFollowVowel(char)`.
fn is_follow_vowel(c: u16) -> bool {
    matches!(c, 0x0E30 | 0x0E32 | 0x0E33 | 0x0E45)
}

/// Equivalent to the private `isDanglingMark(char)`.
fn is_dangling_mark(c: u16) -> bool {
    is_above_or_below_vowel(c) || is_tone_mark_or_thanthakhat(c) || matches!(c, 0x0E4D | 0x0E4E)
}

/// Equivalent to the private `isDeduplicable(char)`.
fn is_deduplicable(c: u16) -> bool {
    matches!(c, 0x0E30..=0x0E3A | 0x0E45 | 0x0E47..=0x0E4E)
}
