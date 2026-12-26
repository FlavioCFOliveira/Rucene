//! The rewriting of a pattern compiled with `Pattern.CANON_EQ`:
//! `Pattern.normalize`, which replaces each cluster of the pattern outside a
//! class by the alternation of its canonical equivalents, and each class by
//! its NFC form.

use super::ch;
use super::classes::Property;
use super::unicode::{code_points, combining_class, next_boundary, nfc, nfd};

/// The combining marks of one cluster past which Java gives up with
/// `OutOfMemoryError("Pattern too complex")`, the permutations of 13 marks
/// being more than an array holds.
const MAX_MARKS: usize = 12;

/// Java's refusal of a cluster with too many marks.
pub(super) struct TooComplex;

/// `Pattern.normalize(String)`: the code points of the rewritten pattern.
pub(super) fn normalize(pattern: &[u16]) -> Result<Vec<u32>, TooComplex> {
    let is = |unit: u16, c: char| u32::from(unit) == ch(c);
    let mut out = Vec::with_capacity(pattern.len());
    let mut last = 0u16;
    let mut slice_start = 0;
    // Java's `char` counter: a `]` outside a class wraps it.
    let mut depth = 0u16;
    let mut i = 0;
    while i < pattern.len() {
        let unit = pattern[i];
        if depth == 0 && is(unit, '\\') && pattern.get(i + 1).is_some_and(|&next| is(next, '\\')) {
            i += 2;
            last = 0;
            continue;
        }
        if is(unit, '[') && !is(last, '\\') {
            if depth == 0 {
                normalize_slice(&pattern[slice_start..i], &mut out)?;
                slice_start = i;
            }
            depth = depth.wrapping_add(1);
        } else if is(unit, ']') && !is(last, '\\') {
            depth = depth.wrapping_sub(1);
            if depth == 0 {
                out.extend(nfc(&code_points(&pattern[slice_start..=i])));
                slice_start = i + 1;
            }
        }
        last = unit;
        i += 1;
    }
    normalize_slice(&pattern[slice_start..], &mut out)?;
    Ok(out)
}

/// `Pattern.normalizeSlice`: a part of the pattern outside its classes.
fn normalize_slice(src: &[u16], out: &mut Vec<u32>) -> Result<(), TooComplex> {
    let ascii = src.iter().take_while(|&&unit| unit < 0x80).count();
    if ascii == src.len() {
        out.extend(src.iter().map(|&unit| u32::from(unit)));
        return Ok(());
    }
    // The ASCII character before the first other one may be its base.
    let mut at = ascii.saturating_sub(1);
    out.extend(src[..at].iter().map(|&unit| u32::from(unit)));
    let mark = Property::of(r"[\p{gc=Mn}]");
    while at < src.len() {
        if src[at] < 0x80 && b".$|()[]{}^?*+\\".contains(&(src[at] as u8)) {
            out.push(u32::from(src[at]));
            at += 1;
            continue;
        }
        let end = next_boundary(src, at, src.len());
        let cluster = code_points(&src[at..end]);
        at = end;
        let decomposed = nfd(&cluster);
        if decomposed.len() > 1 && mark.is(decomposed[1]) {
            let mut alternatives = vec![cluster];
            add_equivalents(&decomposed, &mut alternatives)?;
            push_alternation(&alternatives, out);
            continue;
        }
        let composed = nfc(&cluster);
        if cluster != composed && decomposed != composed {
            push_alternation(&[cluster, decomposed, composed], out);
        } else if cluster != decomposed {
            push_alternation(&[cluster, decomposed], out);
        } else {
            out.extend(cluster);
        }
    }
    Ok(())
}

/// `(?:a|b|…)`.
fn push_alternation(alternatives: &[Vec<u32>], out: &mut Vec<u32>) {
    out.extend("(?:".chars().map(ch));
    for (n, alternative) in alternatives.iter().enumerate() {
        if n > 0 {
            out.push(ch('|'));
        }
        out.extend(alternative);
    }
    out.push(ch(')'));
}

/// `Pattern.produceEquivalentAlternation`: every canonical equivalent of a
/// character and its marks, added once each, in the order Java finds them.
fn add_equivalents(src: &[u32], out: &mut Vec<Vec<u32>>) -> Result<(), TooComplex> {
    let add = |sequence: &[u32], out: &mut Vec<Vec<u32>>| {
        if !out.iter().any(|known| known == sequence) {
            out.push(sequence.to_vec());
        }
    };
    if src.len() == 1 {
        add(src, out);
        return Ok(());
    }
    for marks in permutations(&src[1..])? {
        let mut next = vec![src[0]];
        next.extend(marks);
        add(&next, out);
        // `composeOneStep`: the first mark composed into the base.
        let composed = nfc(&next[..2]);
        if composed != next[..2] {
            add_equivalents(&[&composed, &next[2..]].concat(), out)?;
        }
    }
    Ok(())
}

/// `Pattern.producePermutations`: the orders of the marks in which no two
/// marks of one combining class change places.
fn permutations(marks: &[u32]) -> Result<Vec<Vec<u32>>, TooComplex> {
    if marks.len() > MAX_MARKS {
        return Err(TooComplex);
    }
    if marks.len() == 1 {
        return Ok(vec![marks.to_vec()]);
    }
    let mut out = Vec::new();
    for (x, &mark) in marks.iter().enumerate() {
        if marks[..x]
            .iter()
            .any(|&before| combining_class(before) == combining_class(mark))
        {
            continue;
        }
        let others = [&marks[..x], &marks[x + 1..]].concat();
        for rest in permutations(&others)? {
            out.push([&[mark], rest.as_slice()].concat());
        }
    }
    Ok(out)
}
