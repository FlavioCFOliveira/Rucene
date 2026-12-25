//! What the units engine asks of the JDK's character data beyond the case
//! mappings: code points of a UTF-16 sequence, grapheme clusters
//! (`jdk.internal.util.regex.Grapheme`), and the normalization forms NFC and
//! NFD (`java.text.Normalizer`) that `CANON_EQ` needs.
//!
//! The algorithms are Unicode's (UAX #29 for the clusters, UAX #15 for the
//! forms); the data in [`super::unicode_tables`] was read from the JDK.

use super::tables;
use super::unicode_tables::{COMBINING_CLASSES, COMPOSITIONS, DECOMPOSITIONS, GRAPHEME_TYPES};

/// `Character.isHighSurrogate(char)`.
#[inline]
pub(super) fn is_high(unit: u16) -> bool {
    unit & 0xFC00 == 0xD800
}

/// `Character.isLowSurrogate(char)`.
#[inline]
pub(super) fn is_low(unit: u16) -> bool {
    unit & 0xFC00 == 0xDC00
}

#[inline]
fn pair(high: u16, low: u16) -> u32 {
    0x10000 + ((u32::from(high) - 0xD800) << 10) + (u32::from(low) - 0xDC00)
}

/// `Character.codePointAt(CharSequence, int)` and the units it spans.
#[inline]
pub(super) fn code_point_at(text: &[u16], i: usize) -> (u32, usize) {
    let unit = text[i];
    if is_high(unit) {
        if let Some(&low) = text.get(i + 1) {
            if is_low(low) {
                return (pair(unit, low), 2);
            }
        }
    }
    (u32::from(unit), 1)
}

/// `Character.codePointBefore(CharSequence, int)` and the units it spans.
#[inline]
pub(super) fn code_point_before(text: &[u16], i: usize) -> (u32, usize) {
    let unit = text[i - 1];
    if is_low(unit) && i >= 2 && is_high(text[i - 2]) {
        return (pair(text[i - 2], unit), 2);
    }
    (u32::from(unit), 1)
}

/// The code points of a UTF-16 sequence, unpaired surrogates as themselves.
pub(super) fn code_points(text: &[u16]) -> Vec<u32> {
    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let (c, len) = code_point_at(text, i);
        out.push(c);
        i += len;
    }
    out
}

/// The value `(first, last, value)` ranges, sorted, give `c`; 0 outside them.
fn range_value(ranges: &[(u32, u32, u8)], c: u32) -> u8 {
    let at = ranges.partition_point(|&(_, last, _)| last < c);
    match ranges.get(at) {
        Some(&(first, _, value)) if first <= c => value,
        _ => 0,
    }
}

/// Whether sorted ranges hold `c`.
pub(super) fn in_ranges(ranges: &[(u32, u32)], c: u32) -> bool {
    let at = ranges.partition_point(|&(_, last)| last < c);
    ranges.get(at).is_some_and(|&(first, _)| first <= c)
}

// ---------------------------------------------------------------------------
// Grapheme clusters
// ---------------------------------------------------------------------------

const OTHER: u8 = 0;
const CR: u8 = 1;
const LF: u8 = 2;
const CONTROL: u8 = 3;
const EXTEND: u8 = 4;
const ZWJ: u8 = 5;
const RI: u8 = 6;
const PREPEND: u8 = 7;
const SPACING_MARK: u8 = 8;
const L: u8 = 9;
const V: u8 = 10;
const T: u8 = 11;
const LV: u8 = 12;
const LVT: u8 = 13;
const EXTENDED_PICTOGRAPHIC: u8 = 14;

/// The first of the Hangul syllables, how many there are, and how many share
/// a leading consonant and a vowel.
const HANGUL_BASE: u32 = 0xAC00;
const HANGUL_COUNT: u32 = 11172;
const HANGUL_T_COUNT: u32 = 28;

/// The grapheme type of a code point, `Grapheme.getType(int)`.
fn grapheme_type(c: u32) -> u8 {
    if (0x20..0x7F).contains(&c) {
        return OTHER;
    }
    let syllable = c.wrapping_sub(HANGUL_BASE);
    if syllable < HANGUL_COUNT {
        return if syllable.is_multiple_of(HANGUL_T_COUNT) {
            LV
        } else {
            LVT
        };
    }
    range_value(GRAPHEME_TYPES, c)
}

/// Whether a cluster may break between two types, rules GB3 to GB9b, GB999
/// and the part of GB11 that needs no history.
fn may_break(before: u8, after: u8) -> bool {
    if before == CR && after == LF {
        return false;
    }
    if (CR..=CONTROL).contains(&before) || (CR..=CONTROL).contains(&after) {
        return true;
    }
    if matches!(after, EXTEND | ZWJ | SPACING_MARK) || before == PREPEND {
        return false;
    }
    !matches!(
        (before, after),
        (L, L | V | LV | LVT) | (LV | V, V | T) | (LVT | T, T)
    )
}

/// The length in units of the rest of an Indic conjunct (rule GB9c) after its
/// first consonant: `Extend`s and at least one linker, then a consonant.
fn conjunct_rest(text: &[u16], from: usize, end: usize) -> Option<usize> {
    let mut linked = false;
    let mut at = from;
    while at < end {
        let (c, len) = code_point_at(text, at);
        at += len;
        if in_ranges(tables::INCB_LINKER, c) {
            linked = true;
        } else if in_ranges(tables::INCB_CONSONANT, c) {
            return linked.then_some(at - from);
        } else if !in_ranges(tables::INCB_EXTEND, c) {
            return None;
        }
    }
    None
}

/// The first grapheme cluster boundary after `from`, with no regard to what
/// precedes it.
///
/// Equivalent to `Grapheme.nextBoundary(CharSequence, int, int)`.
///
/// # Panics
///
/// `StringIndexOutOfBoundsException` at the end of the input, which JDK 25
/// throws from `\b{g}` once a part of the pattern before it has reached the
/// end and the match has backtracked.
pub(super) fn next_boundary(text: &[u16], from: usize, end: usize) -> usize {
    assert!(
        from < text.len(),
        "java.lang.StringIndexOutOfBoundsException: Index {from} out of bounds for length {}",
        text.len()
    );
    let (mut c0, len) = code_point_at(text, from);
    let mut at = from + len;
    let mut t0 = grapheme_type(c0);
    let mut regional = u32::from(t0 == RI);
    let pictographic = t0 == EXTENDED_PICTOGRAPHIC;
    while at < end {
        let (c1, len) = code_point_at(text, at);
        let t1 = grapheme_type(c1);
        if in_ranges(tables::INCB_CONSONANT, c0) {
            if let Some(rest) = conjunct_rest(text, at, end) {
                // Java goes on from the conjunct's end with the type and the
                // code point of its first consonant.
                at += rest;
                continue;
            }
        }
        let emoji_sequence = pictographic && t0 == ZWJ && t1 == EXTENDED_PICTOGRAPHIC;
        let flag = regional % 2 == 1 && t0 == RI && t1 == RI;
        if !emoji_sequence && !flag && may_break(t0, t1) {
            // `at` is past `from` here: one code point was consumed.
            break;
        }
        regional += u32::from(t1 == RI);
        c0 = c1;
        t0 = t1;
        at += len;
    }
    at
}

// ---------------------------------------------------------------------------
// Normalization
// ---------------------------------------------------------------------------

/// The canonical combining class, `sun.text.Normalizer.getCombiningClass`.
pub(super) fn combining_class(c: u32) -> u8 {
    if c < 0x300 {
        return 0;
    }
    range_value(COMBINING_CLASSES, c)
}

/// The canonical decomposition of `text`, `Normalizer.normalize(s, NFD)`.
pub(super) fn nfd(text: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(text.len());
    for &c in text {
        let syllable = c.wrapping_sub(HANGUL_BASE);
        if syllable < HANGUL_COUNT {
            out.push(0x1100 + syllable / 588);
            out.push(0x1161 + syllable % 588 / HANGUL_T_COUNT);
            if syllable % HANGUL_T_COUNT != 0 {
                out.push(0x11A7 + syllable % HANGUL_T_COUNT);
            }
        } else if let Ok(at) = DECOMPOSITIONS.binary_search_by_key(&c, |&(key, _)| key) {
            out.extend_from_slice(DECOMPOSITIONS[at].1);
        } else {
            out.push(c);
        }
    }
    // Canonical ordering: each run of marks sorted, stably, by class.
    let mut i = 0;
    while i < out.len() {
        if combining_class(out[i]) == 0 {
            i += 1;
            continue;
        }
        let run = i;
        while i < out.len() && combining_class(out[i]) != 0 {
            i += 1;
        }
        out[run..i].sort_by_key(|&c| combining_class(c));
    }
    out
}

/// The primary composite of two code points, if any.
fn compose_pair(first: u32, second: u32) -> Option<u32> {
    // Hangul: a leading consonant and a vowel, or an LV syllable and a
    // trailing consonant.
    let (l, v) = (first.wrapping_sub(0x1100), second.wrapping_sub(0x1161));
    if l < 19 && v < 21 {
        return Some(HANGUL_BASE + (l * 21 + v) * HANGUL_T_COUNT);
    }
    let (syllable, t) = (first.wrapping_sub(HANGUL_BASE), second.wrapping_sub(0x11A7));
    if syllable < HANGUL_COUNT && syllable % HANGUL_T_COUNT == 0 && (1..HANGUL_T_COUNT).contains(&t)
    {
        return Some(first + t);
    }
    COMPOSITIONS
        .binary_search_by_key(&(first, second), |&(a, b, _)| (a, b))
        .ok()
        .map(|at| COMPOSITIONS[at].2)
}

/// The canonical composition of `text`, `Normalizer.normalize(s, NFC)`.
pub(super) fn nfc(text: &[u32]) -> Vec<u32> {
    let decomposed = nfd(text);
    let mut out: Vec<u32> = Vec::with_capacity(decomposed.len());
    let mut starter: Option<usize> = None;
    // The class of the last code point kept after the starter; `None` when
    // nothing separates it from the next one.
    let mut last_class: Option<u8> = None;
    for c in decomposed {
        let class = combining_class(c);
        if let Some(at) = starter {
            let blocked = last_class.is_some_and(|last| last >= class);
            if !blocked {
                if let Some(composite) = compose_pair(out[at], c) {
                    out[at] = composite;
                    continue;
                }
            }
        }
        if class == 0 {
            starter = Some(out.len());
            last_class = None;
        } else {
            last_class = Some(class);
        }
        out.push(c);
    }
    out
}
