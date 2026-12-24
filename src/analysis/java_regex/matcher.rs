//! `java.util.regex.Matcher` over a [`JavaPattern`](super::JavaPattern).
//!
//! The analysis classes that run a `Pattern` over text — `PatternTokenizer`,
//! `PatternReplaceFilter`, `PatternReplaceCharFilter`,
//! `PatternCaptureGroupTokenFilter`, `PatternTypingFilter` of
//! `lucene/analysis/common` — drive a `Matcher` step by step: `find()`,
//! `start(int)`/`end(int)` in UTF-16 units, `appendReplacement` and
//! `appendTail` with Java's replacement syntax, `replaceAll` and
//! `replaceFirst`. This module reproduces those methods from the JDK 25
//! `Matcher` specification (`java/util/regex/Matcher.java`, read as
//! specification, not copied): the matcher's state is Java's `first`, `last`,
//! `groups` and `lastAppendPosition`, and each method updates it as the JDK's
//! does. The region is always the whole input, with anchoring and opaque
//! bounds, the defaults a matcher has after `reset`.

use std::fmt;

use crate::error::{LuceneError, Result};

use super::engine::State;
use super::{Fast, JavaPattern, Precheck};

/// Whether the UTF-16 units of `needle` occur in `haystack`.
fn contains_units(haystack: &[u16], needle: &str) -> bool {
    let needle: Vec<u16> = needle.encode_utf16().collect();
    needle.is_empty()
        || haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// The UTF-16 index whose character starts at byte `byte` of the haystack (a
/// match bound is always one), by the matcher's `byte_of_unit`, empty for an
/// ASCII input.
fn unit_of_byte(byte_of_unit: &[usize], byte: usize) -> i32 {
    if byte_of_unit.is_empty() {
        return byte as i32;
    }
    byte_of_unit
        .binary_search(&byte)
        .expect("INVARIANT: a match bound is a character boundary") as i32
}

/// The class of the exceptions `start`, `end` and `group` throw for a group
/// the pattern does not have.
const INDEX_OUT_OF_BOUNDS: &str = "java.lang.IndexOutOfBoundsException";

/// A matcher of a [`JavaPattern`] over a character sequence.
///
/// Equivalent to `java.util.regex.Matcher`, for the methods the analysis
/// classes call. Indices are UTF-16 indices into the input, as Java's are.
///
/// The input is matched unit by unit, so an unpaired surrogate is a character
/// of its own and a search may start inside a surrogate pair, wherever Java's
/// may. A pattern whose meaning `fancy-regex` shares (see the
/// [module documentation](super)) is run by it over an input without
/// surrogates, and by the units engine over any other.
pub struct JavaMatcher {
    pattern: JavaPattern,
    /// The input, Java's `text`.
    text: Vec<u16>,
    /// Whether `fancy-regex` matches this input: the pattern has a
    /// translation and the input no surrogate.
    fast: bool,
    /// The input as `fancy-regex` reads it, when `fast`.
    haystack: String,
    /// For each index of the input, and its length, the byte offset in
    /// `haystack` that starts it. Left empty when the input is ASCII
    /// (`ascii`), where the offset is the index itself, or not `fast`.
    byte_of_unit: Vec<usize>,
    /// Whether every unit of the input is below U+0080, so that the
    /// haystack's bytes are the input's units, one for one.
    ascii: bool,
    /// Java's `groups`, `first`, `last` and what else a match writes.
    state: State,
    /// The last operation, when `fancy-regex` answered it without a match.
    /// Java's `last` then holds the end of the last sub-pattern that matched,
    /// from where a further `find()` goes on; it is computed only for that
    /// call (see [`settle`](Self::settle)).
    unsettled: Option<Failed>,
    /// Java's `lastAppendPosition`.
    last_append_position: i32,
}

/// A failed operation of [`JavaMatcher`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failed {
    /// `search(int)`, from this index.
    Search(usize),
    /// `matches()`.
    Matches,
}

impl fmt::Debug for JavaMatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `Matcher.toString()`.
        write!(
            f,
            "java.util.regex.Matcher[pattern={} region=0,{} lastmatch=]",
            self.pattern.pattern(),
            self.text.len()
        )
    }
}

impl JavaMatcher {
    /// Equivalent to `Matcher(Pattern, CharSequence)`, which
    /// `Pattern.matcher(CharSequence)` calls: a matcher over `input`, reset.
    pub(crate) fn new(pattern: JavaPattern, input: &[u16]) -> Self {
        let group_count = pattern.group_count();
        let mut matcher = Self {
            pattern,
            text: Vec::new(),
            fast: false,
            haystack: String::new(),
            byte_of_unit: Vec::new(),
            ascii: true,
            state: State::new(group_count),
            unsettled: None,
            last_append_position: 0,
        };
        matcher.set_text(input);
        matcher.reset();
        matcher
    }

    /// Installs `input` as the text, with the view of it `fancy-regex` reads
    /// when it is to match it.
    fn set_text(&mut self, input: &[u16]) {
        self.text.clear();
        self.text.extend_from_slice(input);
        self.haystack.clear();
        self.byte_of_unit.clear();
        self.fast =
            self.pattern.fast.is_some() && !input.iter().any(|&unit| unit & 0xF800 == 0xD800);
        if !self.fast {
            return;
        }
        // PERF: an ASCII input (every token after `ASCIIFoldingFilter`) is
        // its own haystack, and its unit and byte offsets coincide, so no
        // offset table is built.
        self.ascii = input.iter().all(|&unit| unit < 0x80);
        if self.ascii {
            self.haystack
                .extend(input.iter().map(|&unit| char::from(unit as u8)));
            return;
        }
        for &unit in input {
            self.byte_of_unit.push(self.haystack.len());
            self.haystack.push(
                char::from_u32(u32::from(unit)).expect("INVARIANT: the input has no surrogate"),
            );
        }
        self.byte_of_unit.push(self.haystack.len());
    }

    /// The byte offset in the haystack that starts UTF-16 index `unit` (or
    /// ends the input, for its length); see `byte_of_unit`.
    fn byte_of_unit(&self, unit: usize) -> usize {
        if self.ascii {
            unit
        } else {
            self.byte_of_unit[unit]
        }
    }

    /// The pattern this matcher interprets, `Matcher.pattern()`.
    pub fn pattern(&self) -> &JavaPattern {
        &self.pattern
    }

    /// The input, as UTF-16 units.
    pub fn text(&self) -> &[u16] {
        &self.text
    }

    /// Resets this matcher: no match, the search starting at the beginning
    /// of the input.
    ///
    /// Equivalent to `Matcher.reset()`.
    pub fn reset(&mut self) -> &mut Self {
        self.state.reset();
        self.unsettled = None;
        self.last_append_position = 0;
        self
    }

    /// Resets this matcher with a new input sequence.
    ///
    /// Equivalent to `Matcher.reset(CharSequence)`.
    pub fn reset_input(&mut self, input: &[u16]) -> &mut Self {
        self.set_text(input);
        self.reset()
    }

    /// Whether [`find`](Self::find) can succeed right after
    /// [`reset_input`](Self::reset_input)`(input)`: false only when it
    /// cannot, decided on the UTF-16 units themselves, before any of the
    /// matcher's input is built. The matcher's state is not changed.
    ///
    /// The answer is the pattern's literal pre-check (see
    /// `Fast::may_match_from`): when every match must contain one
    /// string, `find` from the start of the input fails unless `input` holds
    /// that string. Any other pattern may match.
    ///
    /// No JDK counterpart: Java's `Matcher` reads its `CharSequence` in
    /// place, so a failing `reset` and `find` build nothing; this lets a
    /// caller skip the port's input build in the same case.
    pub fn may_find_in_chars(&self, input: &[u16]) -> bool {
        match self.pattern.fast.as_ref().and_then(Fast::precheck) {
            // A match of the literal is a run of its UTF-16 units in `input`.
            Some(Precheck::Literal(literal)) => contains_units(input, literal),
            _ => true,
        }
    }

    /// The number of capturing groups in this matcher's pattern.
    ///
    /// Equivalent to `Matcher.groupCount()`.
    pub fn group_count(&self) -> usize {
        self.pattern.group_count()
    }

    /// Attempts to find the next subsequence of the input that matches the
    /// pattern: from the beginning of the input after a reset, else from the
    /// end of the previous match, one character further when that match was
    /// empty.
    ///
    /// Equivalent to `Matcher.find()`.
    pub fn find(&mut self) -> bool {
        self.settle();
        let mut next_search_index = self.state.last;
        if next_search_index == self.state.first {
            next_search_index += 1;
        }
        // If next search starts beyond region then it fails
        if next_search_index > self.text.len() as i32 {
            self.state.groups.fill(-1);
            return false;
        }
        self.search(next_search_index.max(0) as usize)
    }

    /// Gives `last` the value Java's matcher has after an operation that
    /// `fancy-regex` answered without a match, by running that operation
    /// again on the units engine.
    fn settle(&mut self) {
        let Some(failed) = self.unsettled.take() else {
            return;
        };
        let program = &self.pattern.program;
        let matched = match failed {
            Failed::Search(from) => self.state.search(program, &self.text, from),
            Failed::Matches => self.state.match_whole(program, &self.text),
        };
        debug_assert!(!matched, "the two engines disagree on {:?}", self.pattern);
    }

    /// Attempts to match the entire input against the pattern; on success
    /// the groups hold the match.
    ///
    /// Equivalent to `Matcher.matches()`, the package-private
    /// `match(from, ENDANCHOR)` from the start of the input (the region is
    /// always the whole input): the groups are cleared, a failed match
    /// leaves no match, a successful one sets `first`, `last` and the
    /// groups.
    pub fn matches(&mut self) -> bool {
        let fast = match &self.pattern.fast {
            Some(fast) if self.fast => fast,
            _ => {
                return self.state.match_whole(&self.pattern.program, &self.text);
            }
        };
        let captures = fast
            .whole_regex()
            .captures(self.haystack.as_str())
            .expect("INVARIANT: the engine has no backtracking limit");
        let matched = Self::answer(&mut self.state, &self.byte_of_unit, captures.as_ref());
        self.unsettled = (!matched).then_some(Failed::Matches);
        matched
    }

    /// Writes what `fancy-regex` answered as Java's matcher records it.
    fn answer(
        state: &mut State,
        byte_of_unit: &[usize],
        captures: Option<&fancy_regex::Captures<'_, str>>,
    ) -> bool {
        let Some(captures) = captures else {
            state.groups.fill(-1);
            state.first = -1;
            return false;
        };
        for (group, bounds) in state.groups.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let (start, end) = captures.get(group).map_or((-1, -1), |m| {
                (
                    unit_of_byte(byte_of_unit, m.start()),
                    unit_of_byte(byte_of_unit, m.end()),
                )
            });
            *bounds = [start, end];
        }
        state.first = state.groups[0];
        state.last = state.groups[1];
        true
    }

    /// Equivalent to the package-private `Matcher.search(int)`: an unanchored
    /// search from `from`.
    fn search(&mut self, from: usize) -> bool {
        let fast = match &self.pattern.fast {
            Some(fast) if self.fast => fast,
            _ => {
                return self.state.search(&self.pattern.program, &self.text, from);
            }
        };
        let pos = self.byte_of_unit(from);
        // PERF: a necessary condition, checked by the plain automaton before
        // the backtracking engine runs (see `Fast::may_match_from`).
        let captures = if fast.may_match_from(self.haystack.as_str(), pos) {
            fast.find_regex()
                .captures_from_pos(self.haystack.as_str(), pos)
                .expect("INVARIANT: the engine has no backtracking limit")
        } else {
            None
        };
        let matched = Self::answer(&mut self.state, &self.byte_of_unit, captures.as_ref());
        self.unsettled = (!matched).then_some(Failed::Search(from));
        matched
    }

    /// `Matcher.hasMatch()`: whether the last match operation succeeded.
    pub fn has_match(&self) -> bool {
        self.state.first >= 0
    }

    /// The private `checkMatch()`.
    fn check_match(&self) -> Result<()> {
        if self.has_match() {
            Ok(())
        } else {
            Err(LuceneError::illegal_state("No match found"))
        }
    }

    /// The private `checkGroup(int)`.
    fn check_group(&self, group: i32) -> Result<()> {
        if group < 0 || group > self.group_count() as i32 {
            return Err(LuceneError::unchecked(
                INDEX_OUT_OF_BOUNDS,
                format!("No group {group}"),
            ));
        }
        Ok(())
    }

    /// The start index of the previous match, `Matcher.start()`.
    ///
    /// # Errors
    ///
    /// `IllegalStateException` "No match found" when there is no match.
    pub fn start(&self) -> Result<i32> {
        self.check_match()?;
        Ok(self.state.first)
    }

    /// The start index of the subsequence captured by `group` during the
    /// previous match, `-1` if the group did not participate.
    ///
    /// Equivalent to `Matcher.start(int)`.
    ///
    /// # Errors
    ///
    /// `IllegalStateException` "No match found" when there is no match, and
    /// `IndexOutOfBoundsException` "No group N" for a group the pattern does
    /// not have.
    pub fn start_group(&self, group: i32) -> Result<i32> {
        self.check_match()?;
        self.check_group(group)?;
        Ok(self.state.groups[group as usize * 2])
    }

    /// The offset after the last character matched, `Matcher.end()`.
    ///
    /// # Errors
    ///
    /// As [`start`](Self::start).
    pub fn end(&self) -> Result<i32> {
        self.check_match()?;
        Ok(self.state.last)
    }

    /// The offset after the last character of the subsequence captured by
    /// `group` during the previous match, `-1` if the group did not
    /// participate.
    ///
    /// Equivalent to `Matcher.end(int)`.
    ///
    /// # Errors
    ///
    /// As [`start_group`](Self::start_group).
    pub fn end_group(&self, group: i32) -> Result<i32> {
        self.check_match()?;
        self.check_group(group)?;
        Ok(self.state.groups[group as usize * 2 + 1])
    }

    /// The input subsequence captured by `group` during the previous match,
    /// `None` if the group did not participate.
    ///
    /// Equivalent to `Matcher.group(int)`.
    ///
    /// # Errors
    ///
    /// As [`start_group`](Self::start_group).
    pub fn group(&self, group: i32) -> Result<Option<Vec<u16>>> {
        self.check_match()?;
        self.check_group(group)?;
        let (start, end) = (
            self.state.groups[group as usize * 2],
            self.state.groups[group as usize * 2 + 1],
        );
        if start == -1 || end == -1 {
            return Ok(None);
        }
        Ok(Some(self.text[start as usize..end as usize].to_vec()))
    }

    /// The text of every group of the last match, for a caller that knows
    /// there is one; an unpaired surrogate reads as U+FFFD.
    pub(crate) fn group_texts(&self) -> Vec<Option<String>> {
        self.state
            .groups
            .as_chunks::<2>()
            .0
            .iter()
            .map(|bounds| {
                (bounds[0] >= 0).then(|| {
                    String::from_utf16_lossy(&self.text[bounds[0] as usize..bounds[1] as usize])
                })
            })
            .collect()
    }

    /// The start of the last match, for a caller that knows there is one.
    pub(crate) fn match_start(&self) -> usize {
        self.state.first as usize
    }

    /// The end of the last match, for a caller that knows there is one.
    pub(crate) fn match_end(&self) -> usize {
        self.state.last as usize
    }

    /// Implements a non-terminal append-and-replace step: appends the input
    /// from the append position up to the match, then `replacement` with its
    /// group references expanded, and moves the append position to the end
    /// of the match.
    ///
    /// Equivalent to `Matcher.appendReplacement(StringBuffer, String)` (and
    /// its `StringBuilder` twin): in `replacement`, `$g` names a group by
    /// number (the longest run of digits that is a group of the pattern) and
    /// `${name}` by name, and `\` escapes the next character.
    ///
    /// # Errors
    ///
    /// `IllegalStateException` "No match found" when there is no match;
    /// `IllegalArgumentException` with Java's messages for a malformed
    /// replacement, after which `sb` is as it was; and
    /// `IndexOutOfBoundsException` "No group N" for a number the pattern has
    /// no group for, after which `sb` keeps what was appended, as Java's
    /// does.
    pub fn append_replacement(&mut self, sb: &mut Vec<u16>, replacement: &str) -> Result<()> {
        self.check_match()?;
        let cur_len = sb.len();
        // Append the intervening text
        sb.extend_from_slice(
            &self.text[self.last_append_position as usize..self.state.first as usize],
        );
        // Append the match substitution
        if let Err(error) = self.append_expanded_replacement(sb, replacement) {
            if error.is_illegal_argument_exception() {
                sb.truncate(cur_len);
            }
            return Err(error);
        }
        self.last_append_position = self.state.last;
        Ok(())
    }

    /// Equivalent to the private `Matcher.appendExpandedReplacement(Appendable,
    /// String)`. Java walks the replacement by UTF-16 unit and appends each
    /// unit it copies; walking it by character appends the same units, since
    /// no unit of a supplementary character is `\`, `$`, `{`, `}` or a
    /// digit.
    fn append_expanded_replacement(&self, app: &mut Vec<u16>, replacement: &str) -> Result<()> {
        let chars: Vec<char> = replacement.chars().collect();
        let mut buf = [0u16; 2];
        let mut cursor = 0;
        while cursor < chars.len() {
            let mut next_char = chars[cursor];
            if next_char == '\\' {
                cursor += 1;
                if cursor == chars.len() {
                    return Err(LuceneError::illegal_argument(
                        "character to be escaped is missing",
                    ));
                }
                next_char = chars[cursor];
                app.extend_from_slice(next_char.encode_utf16(&mut buf));
                cursor += 1;
            } else if next_char == '$' {
                // Skip past $
                cursor += 1;
                // Throw IAE if this "$" is the last character in replacement
                if cursor == chars.len() {
                    return Err(LuceneError::illegal_argument(
                        "Illegal group reference: group index is missing",
                    ));
                }
                next_char = chars[cursor];
                let ref_num: i32;
                if next_char == '{' {
                    cursor += 1;
                    let begin = cursor;
                    while cursor < chars.len() {
                        next_char = chars[cursor];
                        if next_char.is_ascii_lowercase()
                            || next_char.is_ascii_uppercase()
                            || next_char.is_ascii_digit()
                        {
                            cursor += 1;
                        } else {
                            break;
                        }
                    }
                    if begin == cursor {
                        return Err(LuceneError::illegal_argument(
                            "named capturing group has 0 length name",
                        ));
                    }
                    if next_char != '}' {
                        return Err(LuceneError::illegal_argument(
                            "named capturing group is missing trailing '}'",
                        ));
                    }
                    let gname: String = chars[begin..cursor].iter().collect();
                    if chars[begin].is_ascii_digit() {
                        return Err(LuceneError::illegal_argument(format!(
                            "capturing group name {{{gname}}} starts with digit character"
                        )));
                    }
                    let Some(&number) = self.pattern.named_groups().get(&gname) else {
                        return Err(LuceneError::illegal_argument(format!(
                            "No group with name {{{gname}}}"
                        )));
                    };
                    ref_num = number as i32;
                    cursor += 1;
                } else {
                    // The first number is always a group
                    let first_digit = next_char as i32 - '0' as i32;
                    if !(0..=9).contains(&first_digit) {
                        return Err(LuceneError::illegal_argument("Illegal group reference"));
                    }
                    let mut number = first_digit;
                    cursor += 1;
                    // Capture the largest legal group string
                    while cursor < chars.len() {
                        let next_digit = chars[cursor] as i32 - '0' as i32;
                        if !(0..=9).contains(&next_digit) {
                            // not a number
                            break;
                        }
                        let new_ref_num = number.wrapping_mul(10).wrapping_add(next_digit);
                        if (self.group_count() as i32) < new_ref_num {
                            break;
                        }
                        number = new_ref_num;
                        cursor += 1;
                    }
                    ref_num = number;
                }
                // Append group
                let (start, end) = (self.start_group(ref_num)?, self.end_group(ref_num)?);
                if start != -1 && end != -1 {
                    app.extend_from_slice(&self.text[start as usize..end as usize]);
                }
            } else {
                app.extend_from_slice(next_char.encode_utf16(&mut buf));
                cursor += 1;
            }
        }
        Ok(())
    }

    /// Implements a terminal append-and-replace step: appends the input from
    /// the append position to its end.
    ///
    /// Equivalent to `Matcher.appendTail(StringBuffer)`.
    pub fn append_tail(&self, sb: &mut Vec<u16>) {
        sb.extend_from_slice(&self.text[self.last_append_position as usize..]);
    }

    /// Replaces every subsequence of the input that matches the pattern with
    /// `replacement`, its group references expanded as
    /// [`append_replacement`](Self::append_replacement) does.
    ///
    /// Equivalent to `Matcher.replaceAll(String)`, which first resets this
    /// matcher.
    ///
    /// # Errors
    ///
    /// As [`append_replacement`](Self::append_replacement).
    pub fn replace_all(&mut self, replacement: &str) -> Result<Vec<u16>> {
        self.reset();
        let mut result = self.find();
        if result {
            let mut sb = Vec::new();
            loop {
                self.append_replacement(&mut sb, replacement)?;
                result = self.find();
                if !result {
                    break;
                }
            }
            self.append_tail(&mut sb);
            return Ok(sb);
        }
        Ok(self.text.clone())
    }

    /// Replaces the first subsequence of the input that matches the pattern
    /// with `replacement`, its group references expanded as
    /// [`append_replacement`](Self::append_replacement) does.
    ///
    /// Equivalent to `Matcher.replaceFirst(String)`, which first resets this
    /// matcher.
    ///
    /// # Errors
    ///
    /// As [`append_replacement`](Self::append_replacement).
    pub fn replace_first(&mut self, replacement: &str) -> Result<Vec<u16>> {
        self.reset();
        if !self.find() {
            return Ok(self.text.clone());
        }
        let mut sb = Vec::new();
        self.append_replacement(&mut sb, replacement)?;
        self.append_tail(&mut sb);
        Ok(sb)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Fast, JavaPattern, Precheck};
    use super::JavaMatcher;

    /// The input fields (text, haystack, offset table, ASCII flag) and the
    /// match fields (groups, `first`, `last`, `lastAppendPosition`).
    type State = (
        (Vec<u16>, String, Vec<usize>, bool),
        (Vec<i32>, i32, i32, i32),
    );

    /// Every field of the matcher's state.
    fn state(m: &JavaMatcher) -> State {
        (
            (
                m.text.clone(),
                m.haystack.clone(),
                m.byte_of_unit.clone(),
                m.ascii,
            ),
            (
                m.state.groups.clone(),
                m.state.first,
                m.state.last,
                m.last_append_position,
            ),
        )
    }

    /// `may_find_in_chars` answers as the pattern's pre-check over the
    /// haystack from the start, and when it answers false, `find` after
    /// `reset_input_chars` fails; it leaves the matcher's state unchanged.
    #[test]
    fn may_find_in_chars_answers_as_the_precheck() {
        let samples = [
            "",
            "o",
            "oe",
            "oes",
            "acoes",
            "accoes",
            "oesx",
            "xoxes",
            "paes",
            "anzois",
            "ações",
            "x😀oes",
            "😀",
            "😀b",
            "a😀b",
            "aa😀bb",
            "ab",
            "ba",
            "\u{10FFFF}oes",
            "oes\n",
            "OES",
        ];
        // Literal pre-checks (`oes`, `aes`, `ois`, `ab`), automaton
        // pre-checks (`a😀b`, whose supplementary character the translation
        // does not write as a literal, and the classes) and no pre-check (a
        // back reference, which has no translation).
        let patterns = [
            "oes$", "aes$", "ois$", "ab", "a😀b", "(o)(e)?s", "[ab]c", r"(a)\1",
        ];
        let (mut rejected, mut literals) = (0, 0);
        for regex in patterns {
            let pattern = JavaPattern::compile(regex, 0).expect("valid pattern");
            let literal = matches!(
                pattern.fast.as_ref().and_then(Fast::precheck),
                Some(Precheck::Literal(_))
            );
            literals += usize::from(literal);
            let mut m = pattern.matcher(&[]);
            for sample in samples {
                let chars: Vec<u16> = sample.encode_utf16().collect();
                let before = state(&m);
                let may = m.may_find_in_chars(&chars);
                assert_eq!(state(&m), before, "{regex:?} over {sample:?}");
                if literal {
                    // Decided on the characters as the literal pre-check
                    // decides on the haystack.
                    let fast = pattern.fast.as_ref().expect("a translation");
                    assert_eq!(
                        may,
                        fast.may_match_from(sample, 0),
                        "{regex:?} over {sample:?}"
                    );
                } else {
                    // Undecided without a haystack: may match.
                    assert!(may, "{regex:?} over {sample:?}");
                }
                m.reset_input(&chars);
                let found = m.find();
                if !may {
                    assert!(!found, "{regex:?} over {sample:?}");
                    rejected += 1;
                }
            }
        }
        assert_eq!(
            literals, 4,
            "the four literal patterns keep a literal pre-check"
        );
        assert!(rejected > 50, "only {rejected} inputs were rejected");
    }
}
