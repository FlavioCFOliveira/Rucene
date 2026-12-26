//! `java.util.regex` over UTF-16 units: `Pattern` ([`JavaPattern`]) and
//! `Matcher` ([`JavaMatcher`]).
//!
//! `AbstractAnalysisFactory.getPattern` compiles its argument with
//! `java.util.regex.Pattern.compile`, and Rust has no `java.util.regex`. The
//! parser reads a pattern in Java's dialect, as the JDK 25 that runs Lucene
//! 10.6.1 reads it. The parse follows the order in which the JDK reads a
//! pattern, because that order is observable: `\Q…\E` is replaced by escapes
//! before the parse, comments mode skips whitespace and `#` comments wherever
//! the parser looks ahead, a run of literals is one "slice" whose case
//! folding differs from a lone literal's, and the characters below U+0100 of
//! a class accumulate in one set that every intersection of the class refers
//! to, so characters added after an `&&` count in it too.
//!
//! **Two engines.** Every pattern has a program of the `engine` module, a
//! backtracking matcher that takes the steps of the JDK's. A pattern built
//! only of constructs whose meaning `fancy-regex` shares (see
//! `same_in_fancy_regex`, which holds the argument) also has a translation
//! for it, whose character classes are those of `regex-syntax` 0.8 (Unicode
//! 16.0, as the JDK's) and in which every literal, class, property, anchor
//! and boundary is spelled out as an explicit class or look-around. That
//! translation runs over an input without surrogates, where characters and
//! UTF-16 units are the same positions; any other pattern, and any other
//! input, runs on the units engine.
//!
//! OpenJDK's source (GPL with the Classpath Exception) was read as the
//! specification and not copied; `tables`, `unicode_tables` and `names` hold
//! Unicode data read from the JDK through its API.

mod canonical;
mod classes;
mod engine;
#[cfg(test)]
mod jdk_oracle;
mod matcher;
mod names;
mod tables;
mod unicode;
mod unicode_tables;

pub use matcher::JavaMatcher;

use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::sync::{Arc, OnceLock};

use engine::Program;

/// `Pattern.UNIX_LINES`, `(?d)`.
pub const UNIX_LINES: u32 = 0x01;
/// `Pattern.CASE_INSENSITIVE`, `(?i)`.
pub const CASE_INSENSITIVE: u32 = 0x02;
/// `Pattern.COMMENTS`, `(?x)`.
pub const COMMENTS: u32 = 0x04;
/// `Pattern.MULTILINE`, `(?m)`.
pub const MULTILINE: u32 = 0x08;
/// `Pattern.DOTALL`, `(?s)`.
pub const DOTALL: u32 = 0x20;
/// `Pattern.UNICODE_CASE`, `(?u)`.
pub const UNICODE_CASE: u32 = 0x40;
/// `Pattern.CANON_EQ`, `(?c)`.
pub const CANON_EQ: u32 = 0x80;
/// `Pattern.UNICODE_CHARACTER_CLASS`, `(?U)`.
pub const UNICODE_CHARACTER_CLASS: u32 = 0x100;

/// The largest repetition count, `Pattern`'s `MAX_REPS`.
const MAX_REPS: u32 = 0x7FFF_FFFF;

/// The nesting of groups and of classes at which a pattern is refused with
/// Java's "Stack overflow during pattern compilation".
///
/// The JDK refuses a pattern whose nesting overflows the compiling thread's
/// stack; with its default stack that is about a thousand groups or four
/// thousand classes. A Rust program cannot catch the overflow, so the depth
/// is counted instead.
const MAX_NESTING: usize = 4096;

/// The number of `(` and `[` from which a pattern is compiled on a thread of
/// its own, with [`COMPILE_STACK`] bytes of stack: the parser recurses once
/// per nested group or class.
const NESTED: usize = 200;

/// A stack [`MAX_NESTING`] levels fit in.
const COMPILE_STACK: usize = 128 << 20;

/// `Pattern`'s description of a pattern nested too deep.
const STACK_OVERFLOW: &str = "Stack overflow during pattern compilation";

/// The surrogates.
const SURROGATES: (u32, u32) = (0xD800, 0xDFFF);

/// Every code point, as a class range.
const ANY: &str = r"\x{0}-\x{10FFFF}";

/// The line terminators of `.`, `^` and `$` outside `UNIX_LINES` mode.
const LINE_TERMINATORS: &str = r"[\n\r\x{85}\x{2028}\x{2029}]";

/// A pattern `java.util.regex.Pattern` refuses.
///
/// Equivalent to `java.util.regex.PatternSyntaxException`: a description of
/// the error, the index near which it was found (`-1` when unknown), and the
/// pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternSyntaxError {
    description: String,
    index: i64,
    pattern: String,
}

impl fmt::Display for PatternSyntaxError {
    /// The description, the index, the pattern and a caret under the index,
    /// as `PatternSyntaxException.getMessage()` lays them out.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.description)?;
        if self.index >= 0 {
            write!(f, " near index {}", self.index)?;
        }
        write!(f, "\n{}", self.pattern)?;
        if self.index >= 0 && (self.index as usize) < self.pattern.encode_utf16().count() {
            write!(f, "\n{}^", " ".repeat(self.index as usize))?;
        }
        Ok(())
    }
}

impl std::error::Error for PatternSyntaxError {}

/// A compiled `java.util.regex.Pattern`.
///
/// Equivalent to `Pattern.compile(String, int)`. A clone shares everything it
/// holds with the original (each field is shared or copied), as a Java
/// `Matcher` refers to its `Pattern`.
#[derive(Debug, Clone)]
pub struct JavaPattern {
    regex: Arc<str>,
    flags: u32,
    /// The graph of nodes every input can be matched with.
    program: Arc<Program>,
    /// The translation an input without surrogates is matched with, for the
    /// patterns that have one.
    fast: Option<Fast>,
    /// The number of capturing groups, `Matcher.groupCount()`.
    group_count: usize,
    /// The named groups and their numbers, `Pattern.namedGroups()`.
    // PERF: shared, as `regex` is, because `matcher` clones the pattern for
    // each matcher, where Java's `Matcher` refers to its `Pattern`: copying
    // the string and the map was about 2.5 % of the analysis of a one-word
    // query (profile of task #546, round 3).
    named_groups: Arc<HashMap<String, usize>>,
}

/// A pattern in `fancy-regex`.
#[derive(Debug, Clone)]
pub(crate) struct Fast {
    find: fancy_regex::Regex,
    /// The translation anchored at both ends, which only `matches()` runs:
    /// built on its first use and shared by every clone (see
    /// [`whole_regex`](Self::whole_regex)).
    whole: Arc<OnceLock<fancy_regex::Regex>>,
    /// A pattern matching wherever `find` can match (see
    /// [`may_match_from`](Self::may_match_from)); `None` when the
    /// translation has no such pattern. Derived on the first search and
    /// shared by every clone, so a pattern never searched costs nothing.
    precheck: Arc<OnceLock<Option<Precheck>>>,
}

impl Fast {
    /// Compiles a translation; `None` when the engine refuses it, as it does
    /// a repetition its automaton cannot hold or groups nested too deep: the
    /// pattern then runs on the units engine alone.
    fn new(translation: &str) -> Option<Self> {
        let find = fancy_regex::RegexBuilder::new(translation)
            .backtrack_limit(usize::MAX)
            .build()
            .ok()?;
        // PERF: `Pattern.compile` builds one node tree for `find()` and
        // `matches()`. The engine needs two programs, and the anchored one
        // is built on the first `matches()` (most callers only `find()`).
        // What is checked here instead is that it parses: the anchors add a
        // group, so a translation nested to the engine's limit parses
        // unanchored but not anchored.
        fancy_regex::Expr::parse_tree(&whole_pattern(translation)).ok()?;
        Some(Self {
            find,
            whole: Arc::new(OnceLock::new()),
            precheck: Arc::new(OnceLock::new()),
        })
    }

    /// The compiled pattern a [`JavaMatcher`] searches with.
    pub(crate) fn find_regex(&self) -> &fancy_regex::Regex {
        &self.find
    }

    /// The compiled pattern a [`JavaMatcher`] matches the whole input with,
    /// built from the translation `find` runs on the first call.
    ///
    /// The anchored form adds only the two anchors to a translation the
    /// engine already took and `new` checked to parse, so the engine can
    /// refuse it only for its automaton size limit (10 MiB), when the
    /// unanchored automaton sits within a few states of that limit. That
    /// build is retried without the size limit.
    pub(crate) fn whole_regex(&self) -> &fancy_regex::Regex {
        self.whole.get_or_init(|| {
            let anchored = whole_pattern(self.find.as_str());
            fancy_regex::RegexBuilder::new(&anchored)
                .backtrack_limit(usize::MAX)
                .build()
                .or_else(|_| {
                    fancy_regex::RegexBuilder::new(&anchored)
                        .backtrack_limit(usize::MAX)
                        .delegate_size_limit(usize::MAX)
                        .build()
                })
                .expect("INVARIANT: the anchored translation parses (checked by `new`)")
        })
    }

    /// The pre-check, derived on the first call (see `superset_precheck`).
    fn precheck(&self) -> Option<&Precheck> {
        self.precheck
            .get_or_init(|| superset_precheck(self.find.as_str()))
            .as_ref()
    }

    /// Whether `find` can match in `haystack` at or after byte `pos`: false
    /// only when it cannot.
    ///
    /// The answer comes from the pre-check (see `superset_precheck`), which
    /// matches wherever `find` matches: a literal searched as a substring,
    /// or a pattern the engine runs as a plain automaton, without the set-up
    /// of its backtracking machine; a pattern with no pre-check may always
    /// match.
    pub(crate) fn may_match_from(&self, haystack: &str, pos: usize) -> bool {
        match self.precheck() {
            Some(Precheck::Literal(literal)) => match haystack.get(pos..) {
                Some(rest) => contains_literal(rest, literal),
                // Not reached: the matcher searches from a character
                // boundary. A byte search answers the same: the UTF-8 bytes
                // of a literal match a valid haystack only at a boundary.
                None => {
                    literal.is_empty()
                        || haystack.as_bytes()[pos..]
                            .windows(literal.len())
                            .any(|window| window == literal.as_bytes())
                }
            },
            Some(Precheck::Automaton(precheck)) => precheck
                .is_match_input(fancy_regex::RegexInput::new(haystack).from_pos(pos))
                .expect("INVARIANT: the pre-check pattern runs no backtracking engine"),
            None => true,
        }
    }
}

/// What [`JavaPattern::compile`] makes of a pattern.
struct Compiled {
    program: Program,
    /// The `fancy-regex` translation, when both engines agree on the pattern.
    translation: Option<String>,
    group_count: usize,
    named_groups: HashMap<String, usize>,
}

/// Compiles the code points of a pattern: `Pattern.compile()`.
fn compile(chars: Vec<u32>, flags: u32) -> ParseResult<Compiled> {
    let mut parser = Parser::new(chars);
    parser.flags0 = if flags & UNICODE_CHARACTER_CLASS != 0 {
        flags | UNICODE_CASE
    } else {
        flags
    };
    let node = parser.compile()?;
    let group_count = parser.capturing_group_count - 1;
    let translation = same_in_fancy_regex(&node, false, false).then(|| {
        let mut emitter = Emitter {
            bits: &parser.bits,
            out: String::new(),
        };
        emitter.node(&node);
        emitter.out
    });
    Ok(Compiled {
        program: Program::new(&node, &parser.bits, parser.has_supplementary),
        translation,
        group_count,
        named_groups: parser.named_groups,
    })
}

impl JavaPattern {
    /// Compiles `regex` with `flags` (the `Pattern` flag constants of this
    /// module, such as [`CASE_INSENSITIVE`] and [`UNICODE_CASE`]).
    ///
    /// Equivalent to `Pattern.compile(String, int)`; `Pattern.compile(String)`
    /// is `flags` 0.
    ///
    /// # Errors
    ///
    /// A [`PatternSyntaxError`] where `Pattern.compile` throws
    /// `PatternSyntaxException`, and, with [`CANON_EQ`], for a character with
    /// more than twelve combining marks, where it throws
    /// `OutOfMemoryError("Pattern too complex")`.
    pub fn compile(regex: &str, flags: u32) -> Result<Self, PatternSyntaxError> {
        let chars: Vec<u32> = if flags & CANON_EQ != 0 {
            let units: Vec<u16> = regex.encode_utf16().collect();
            canonical::normalize(&units).map_err(|canonical::TooComplex| PatternSyntaxError {
                description: "Pattern too complex".to_string(),
                index: -1,
                pattern: regex.to_string(),
            })?
        } else {
            regex.chars().map(ch).collect()
        };
        let opened = chars.iter().filter(|&&c| c == ch('(') || c == ch('['));
        let compiled = if opened.count() < NESTED {
            compile(chars, flags)?
        } else {
            std::thread::scope(|scope| {
                std::thread::Builder::new()
                    .stack_size(COMPILE_STACK)
                    .spawn_scoped(scope, || compile(chars, flags))
                    .map(|thread| match thread.join() {
                        Ok(compiled) => compiled,
                        Err(panic) => std::panic::resume_unwind(panic),
                    })
            })
            // Without the memory for the stack, the pattern overflows it.
            .unwrap_or_else(|_| {
                Err(PatternSyntaxError {
                    description: STACK_OVERFLOW.to_string(),
                    index: -1,
                    pattern: regex.to_string(),
                })
            })?
        };
        Ok(Self {
            regex: Arc::from(regex),
            flags,
            program: Arc::new(compiled.program),
            fast: compiled.translation.as_deref().and_then(Fast::new),
            group_count: compiled.group_count,
            named_groups: Arc::new(compiled.named_groups),
        })
    }

    /// The number of capturing groups of this pattern, what
    /// `pattern.matcher(input).groupCount()` answers.
    pub fn group_count(&self) -> usize {
        self.group_count
    }

    /// The named capturing groups of this pattern and their numbers,
    /// `Pattern.namedGroups()`.
    pub fn named_groups(&self) -> &HashMap<String, usize> {
        &self.named_groups
    }

    /// Creates a matcher that will match `input` against this pattern.
    ///
    /// Equivalent to `Pattern.matcher(CharSequence)`: `input` is the
    /// character sequence as UTF-16 units, Java's `char`s.
    pub fn matcher(&self, input: &[u16]) -> JavaMatcher {
        JavaMatcher::new(self.clone(), input)
    }

    /// Splits `input` around matches of this pattern.
    ///
    /// Equivalent to `Pattern.split(CharSequence, int)` (and so to
    /// `String.split(String, int)` for a pattern outside that method's
    /// one-character fast path): the substrings before each match, the
    /// remainder after the last; a zero-width match at the start of the input
    /// yields no leading empty substring; `limit > 0` caps the number of
    /// substrings at `limit`, the last holding the rest of the input; `limit
    /// == 0` drops the trailing empty substrings; when no match splits the
    /// input, the input itself is the only substring.
    pub fn split(&self, input: &[u16], limit: i32) -> Vec<Vec<u16>> {
        let mut match_count = 0;
        let mut index = 0usize;
        let match_limited = limit > 0;
        let mut match_list: Vec<Vec<u16>> = Vec::new();
        let mut m = self.matcher(input);

        // Add segments before each match found
        while m.find() {
            let (start, end) = (m.match_start(), m.match_end());
            if !match_limited || match_count < limit - 1 {
                if index == 0 && index == start && start == end {
                    // no empty leading substring included for zero-width match
                    // at the beginning of the input char sequence.
                    continue;
                }
                match_list.push(input[index..start].to_vec());
                index = end;
                match_count += 1;
            } else if match_count == limit - 1 {
                // last one
                match_list.push(input[index..].to_vec());
                index = end;
                match_count += 1;
            }
        }

        // If no match was found, return this
        if index == 0 {
            return vec![input.to_vec()];
        }

        // Add remaining segment
        if !match_limited || match_count < limit {
            match_list.push(input[index..].to_vec());
        }

        // Construct result
        let mut result_size = match_list.len();
        if limit == 0 {
            while result_size > 0 && match_list[result_size - 1].is_empty() {
                result_size -= 1;
            }
        }
        match_list.truncate(result_size);
        match_list
    }

    /// The source of this pattern, `Pattern.pattern()`.
    pub fn pattern(&self) -> &str {
        &self.regex
    }

    /// The flags this pattern was compiled with, `Pattern.flags()`.
    pub fn flags(&self) -> u32 {
        self.flags
    }

    /// Whether the whole of `input` matches this pattern, as
    /// `pattern.matcher(input).matches()` answers.
    pub fn matches(&self, input: &str) -> bool {
        match &self.fast {
            Some(fast) if !has_supplementary(input) => fast
                .whole_regex()
                .is_match(input)
                .expect("INVARIANT: the engine has no backtracking limit"),
            _ => self
                .matcher(&input.encode_utf16().collect::<Vec<_>>())
                .matches(),
        }
    }

    /// The groups of the first match in `input`, as
    /// `pattern.matcher(input).find()` followed by `group(i)` for every `i`
    /// up to `groupCount()` answers: `None` when `find()` returns false;
    /// otherwise the text of each group (index 0 the whole match), `None` for
    /// a group that did not participate. Half of a surrogate pair, which a
    /// Rust string cannot hold, reads as U+FFFD; [`matcher`](Self::matcher)
    /// gives the units.
    pub fn find_groups(&self, input: &str) -> Option<Vec<Option<String>>> {
        if let (Some(fast), false) = (&self.fast, has_supplementary(input)) {
            let captures = fast
                .find
                .captures(input)
                .expect("INVARIANT: the engine has no backtracking limit")?;
            return Some(
                (0..captures.len())
                    .map(|i| captures.get(i).map(|m| m.as_str().to_string()))
                    .collect(),
            );
        }
        let mut matcher = self.matcher(&input.encode_utf16().collect::<Vec<_>>());
        matcher.find().then(|| matcher.group_texts())
    }
}

/// Whether a string holds a supplementary character, two UTF-16 units: a
/// character of four UTF-8 bytes.
fn has_supplementary(input: &str) -> bool {
    input.bytes().any(|byte| byte >= 0xF0)
}

/// A pre-check: a necessary condition for a match of the translation from a
/// position (see `superset_precheck`).
#[derive(Debug)]
enum Precheck {
    /// The pre-check pattern matches exactly this string: a substring search
    /// answers it, with no automaton built.
    Literal(String),
    /// The pre-check pattern, run by the engine as a plain automaton.
    Automaton(fancy_regex::Regex),
}

/// Whether `needle` occurs in `haystack`: [`str::contains`], with a haystack
/// too short for its vectorised search scanned here.
///
/// Both answer the same question by byte comparison (a valid UTF-8 needle
/// occurs in a valid UTF-8 haystack only at character boundaries), so the
/// answer is `str::contains`'s for every input.
// PERF: for a haystack shorter than 16 bytes plus the needle,
// `str::contains` compares every window through a `bcmp` call
// (`core::str::pattern::simd_contains`); analysis tokens average about 6
// bytes, and those calls were 8.9 % of the analysis of the CLI's documents
// (profile of task #546, lane G). The scan tests the first byte inline and
// compares the rest only where it matches.
#[inline]
fn contains_literal(haystack: &str, needle: &str) -> bool {
    let (bytes, wanted) = (haystack.as_bytes(), needle.as_bytes());
    if bytes.len() >= 16 + wanted.len() {
        return haystack.contains(needle);
    }
    let Some((&first, rest)) = wanted.split_first() else {
        return true;
    };
    let Some(last_start) = bytes.len().checked_sub(wanted.len()) else {
        return false;
    };
    (0..=last_start).any(|start| {
        bytes[start] == first
            && bytes[start + 1..start + wanted.len()]
                .iter()
                .zip(rest)
                .all(|(a, b)| a == b)
    })
}

/// The translation `pattern` anchored at both ends of the input, the
/// pattern `matches()` runs.
fn whole_pattern(pattern: &str) -> String {
    format!(r"\A(?:{pattern})\z")
}

/// The pre-check of the engine pattern `pattern`: a pattern with no
/// look-around, assertion or atomic group, which therefore matches wherever
/// `pattern` matches, or `None` when `pattern` holds a construct with no
/// such counterpart.
///
/// **Soundness.** The pre-check is `pattern` with every assertion
/// (`^`, `$`, `\A`, `\z`, `\b`, ...), every look-around, `\K` and `\G`
/// replaced by the empty pattern, and every atomic group by a plain group.
/// Each of those constructs only removes matches: a zero-width condition
/// rejects positions, an atomic group forbids backtracking into it, `\K`
/// and `\G` move or restrict a match's bounds. Every match of `pattern` that
/// starts at or after a position is therefore a match of the pre-check from
/// that position, and a pre-check with no match there proves `pattern` has
/// none. Back references, conditionals, subroutine calls, backtracking
/// verbs, absent operators, `.` and case-insensitive leaves (whose meaning
/// is the backtracking engine's own) have no counterpart here, and give
/// `None`; the translation spells classes out explicitly, so it writes
/// neither `.` nor a case-insensitive leaf outside a back reference.
/// The pre-check is written with `fancy-regex`'s own rendering of a plain
/// pattern (`Expr::to_str`, which the engine uses to delegate such a
/// pattern to its automaton), and is used only when reading it back gives
/// the same plain pattern, so the engine runs exactly the tree derived here.
///
/// A pre-check made only of literal characters (see `literal_of`) matches
/// exactly where that string occurs, and is kept as the string.
fn superset_precheck(pattern: &str) -> Option<Precheck> {
    let tree = fancy_regex::Expr::parse_tree(pattern).ok()?;
    let superset = superset_expr(&tree.expr)?;
    // PERF: a literal pre-check (`oes$` gives `[o][e][s]`) needs no
    // automaton; building one cost a regex-automata build per pattern on the
    // first search, a tenth of the analysis of a one-word query (profile of
    // task #546, round 3).
    if let Some(literal) = literal_of(&superset) {
        return Some(Precheck::Literal(literal));
    }
    let mut rendered = String::new();
    superset.to_str(&mut rendered, 0);
    let reread = fancy_regex::Expr::parse_tree(&rendered).ok()?;
    if !is_plain(&reread.expr) {
        return None;
    }
    let mut rerendered = String::new();
    reread.expr.to_str(&mut rerendered, 0);
    if rerendered != rendered {
        return None;
    }
    fancy_regex::RegexBuilder::new(&rendered)
        .build()
        .ok()
        .map(Precheck::Automaton)
}

/// The string a plain pre-check pattern matches, when it matches exactly one
/// string: a concatenation, possibly grouped, of case-sensitive literals, of
/// classes of one code point (the translation writes a literal character as
/// such a class, `[\x{6F}]`, which `fancy-regex` keeps as `[o]`) and of
/// alternations whose branches all match the same string; `None` for
/// anything else.
fn literal_of(expr: &fancy_regex::Expr) -> Option<String> {
    use fancy_regex::Expr;
    match expr {
        Expr::Empty => Some(String::new()),
        Expr::Literal { val, casei: false } => Some(val.clone()),
        Expr::Delegate {
            inner,
            casei: false,
        } => one_code_point_class(inner).map(String::from),
        Expr::Concat(children) => {
            let mut literal = String::new();
            for child in children {
                literal.push_str(&literal_of(child)?);
            }
            Some(literal)
        }
        // An alternation of one string (`\b` leaves `(?:|)`) matches it.
        Expr::Alt(children) => {
            let (first, rest) = children.split_first()?;
            let literal = literal_of(first)?;
            for child in rest {
                if literal_of(child)? != literal {
                    return None;
                }
            }
            Some(literal)
        }
        Expr::Group(child) => literal_of(child),
        _ => None,
    }
}

/// The code point of a `fancy-regex` class delegate that is the class of one
/// code point, written `[c]` with `c` a letter or a digit, or `[\c]` with `c`
/// an ASCII punctuation character (how `fancy-regex` writes a member that is
/// a metacharacter); `None` for any other class.
fn one_code_point_class(inner: &str) -> Option<char> {
    let body = inner.strip_prefix('[')?.strip_suffix(']')?;
    let mut chars = body.chars();
    match (chars.next()?, chars.next(), chars.next()) {
        (c, None, None) if c.is_alphanumeric() => Some(c),
        ('\\', Some(c), None) if c.is_ascii_punctuation() => Some(c),
        _ => None,
    }
}

/// `expr` with its assertions, look-arounds, `\K` and `\G` replaced by the
/// empty pattern and its atomic groups by plain ones; `None` when `expr`
/// holds a construct with no plain counterpart. See `superset_precheck`.
fn superset_expr(expr: &fancy_regex::Expr) -> Option<fancy_regex::Expr> {
    use fancy_regex::Expr;
    Some(match expr {
        Expr::Empty => Expr::Empty,
        Expr::Literal { casei: false, .. } | Expr::Delegate { casei: false, .. } => expr.clone(),
        // An empty concatenation renders as `(?:)` under a quantifier, where
        // `Expr::Empty` would render as nothing and bind the quantifier to
        // the previous atom.
        Expr::Assertion(_)
        | Expr::LookAround(..)
        | Expr::KeepOut
        | Expr::ContinueFromPreviousMatchEnd => Expr::Concat(Vec::new()),
        // The empty concatenations a removed node leaves are dropped from a
        // concatenation, where they match the empty string at no cost, so
        // the rendering reads back unchanged.
        Expr::Concat(children) => {
            let mut kept = Vec::with_capacity(children.len());
            for child in children {
                match superset_expr(child)? {
                    Expr::Concat(empty) if empty.is_empty() => {}
                    child => kept.push(child),
                }
            }
            Expr::Concat(kept)
        }
        Expr::Alt(children) => {
            Expr::Alt(children.iter().map(superset_expr).collect::<Option<_>>()?)
        }
        Expr::Group(child) => Expr::Group(Arc::new(superset_expr(child)?)),
        // A one-element concatenation renders its child grouped wherever
        // precedence needs it, as a non-capturing group.
        Expr::AtomicGroup(child) => Expr::Concat(vec![superset_expr(child)?]),
        Expr::Repeat {
            child,
            lo,
            hi,
            greedy,
        } => Expr::Repeat {
            child: Box::new(superset_expr(child)?),
            lo: *lo,
            hi: *hi,
            greedy: *greedy,
        },
        _ => return None,
    })
}

/// Whether `expr` is built only of the constructs a pre-check keeps.
fn is_plain(expr: &fancy_regex::Expr) -> bool {
    use fancy_regex::Expr;
    match expr {
        Expr::Empty | Expr::Literal { casei: false, .. } | Expr::Delegate { casei: false, .. } => {
            true
        }
        Expr::Concat(children) | Expr::Alt(children) => children.iter().all(is_plain),
        Expr::Group(child) => is_plain(child),
        Expr::Repeat { child, .. } => is_plain(child),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// The parsed pattern
// ---------------------------------------------------------------------------

/// A predicate over one code point: a literal, a class, a property or `.`.
#[derive(Debug, Clone)]
enum Pred {
    /// An explicit set of code points, and whether Java's predicate is a
    /// `BmpCharPredicate` (see [`Pred::is_bmp`]).
    Set(CharSet, bool),
    /// A class of `regex-syntax`, brackets included.
    Class(String),
    /// The characters below U+0100 a class accumulates, by index into
    /// [`Parser::bits`]; read once the whole pattern is parsed.
    Bits(usize),
    Union(Vec<Pred>),
    And(Box<Pred>, Box<Pred>),
    Not(Box<Pred>),
}

impl Pred {
    fn class(text: &str) -> Self {
        Pred::Class(text.to_string())
    }

    fn not(self) -> Self {
        Pred::Not(Box::new(self))
    }

    fn and(self, other: Pred) -> Self {
        Pred::And(Box::new(self), Box::new(other))
    }

    fn union(self, other: Pred) -> Self {
        match self {
            Pred::Union(mut members) => {
                members.push(other);
                Pred::Union(members)
            }
            first => Pred::Union(vec![first, other]),
        }
    }

    fn ranges(ranges: &[(u32, u32)]) -> Self {
        let mut set = CharSet::default();
        for &(lo, hi) in ranges {
            set.add_range(lo, hi);
        }
        Pred::Set(set, true)
    }

    /// An explicit set whose predicate is no `BmpCharPredicate`.
    fn wide(ranges: &[(u32, u32)]) -> Self {
        match Pred::ranges(ranges) {
            Pred::Set(set, _) => Pred::Set(set, false),
            pred => pred,
        }
    }

    /// Whether Java's predicate is a `BmpCharPredicate`, one that holds no
    /// supplementary character and no surrogate by construction. A pattern
    /// with a predicate that is not starts no match inside a surrogate pair.
    fn is_bmp(&self) -> bool {
        match self {
            Pred::Set(_, bmp) => *bmp,
            Pred::Class(_) | Pred::Not(_) => false,
            Pred::Bits(_) => true,
            Pred::Union(members) => members.iter().all(Pred::is_bmp),
            Pred::And(left, right) => left.is_bmp() && right.is_bmp(),
        }
    }

    fn chars(chars: &str) -> Self {
        let mut set = CharSet::default();
        for c in chars.chars() {
            set.add(c as u32);
        }
        Pred::Set(set, true)
    }
}

/// How a quantifier matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Greed {
    Greedy,
    Lazy,
    Possessive,
}

/// The kind of a parenthesised group.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GroupKind {
    Capturing,
    Named(String),
    NonCapturing,
    Atomic,
    LookAhead,
    NegativeLookAhead,
    LookBehind {
        negative: bool,
        /// Whether the pattern holds a supplementary character or a surrogate
        /// from the group on, so that Java steps back by code point
        /// (`BehindS`).
        supplementary: bool,
    },
}

/// How a slice compares characters: `Slice`, `SliceI` or `SliceU`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fold {
    None,
    Ascii,
    Unicode,
}

/// A zero-width assertion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Assertion {
    /// `^` and `\A`.
    Begin,
    /// `\z`.
    End,
    /// `^` in `MULTILINE` mode, `unix` under `UNIX_LINES`.
    Caret { unix: bool },
    /// `$`, or `\Z` when not `multiline`.
    Dollar { unix: bool, multiline: bool },
    /// `\G`.
    LastMatch,
    /// `\b` (`both`) or `\B`, of Unicode's word characters or ASCII's.
    Bound { both: bool, unicode: bool },
    /// `\b{g}`.
    GraphemeBound,
}

/// A node of the parsed pattern.
#[derive(Debug, Clone)]
enum Node {
    Empty,
    /// One code point.
    Char(Pred),
    /// A class or a property under `CANON_EQ`, Java's `NFCCharProperty`.
    Canonical(Pred),
    /// A run of literals, two or more.
    Slice(Vec<u32>, Fold),
    Sequence(Vec<Node>),
    Alternation(Vec<Node>),
    Group(GroupKind, Box<Node>),
    Repeat {
        body: Box<Node>,
        min: u32,
        max: u32,
        greed: Greed,
        /// Whether it was written without a maximum: `*`, `+`, `{n,}`.
        open: bool,
    },
    /// A back reference to a group number, case-insensitive when `casei` is
    /// set, by Unicode's case mappings when that is true.
    BackRef {
        group: usize,
        casei: Option<bool>,
    },
    /// `\R`, Java's `LineEnding`.
    LineEnding,
    /// `\X`, Java's `XGrapheme`.
    Grapheme,
    Assertion(Assertion),
}

// ---------------------------------------------------------------------------
// Code point sets and Java's case mappings
// ---------------------------------------------------------------------------

/// A set of code points as sorted, disjoint, non-adjacent ranges.
#[derive(Debug, Clone, Default)]
struct CharSet {
    ranges: Vec<(u32, u32)>,
}

impl CharSet {
    fn add(&mut self, c: u32) {
        self.add_range(c, c);
    }

    fn add_range(&mut self, lo: u32, hi: u32) {
        if lo > hi {
            return;
        }
        let at = self
            .ranges
            .partition_point(|&(_, end)| end.saturating_add(1) < lo);
        let mut lo = lo;
        let mut hi = hi;
        let mut until = at;
        while until < self.ranges.len() && self.ranges[until].0 <= hi.saturating_add(1) {
            lo = lo.min(self.ranges[until].0);
            hi = hi.max(self.ranges[until].1);
            until += 1;
        }
        self.ranges.splice(at..until, [(lo, hi)]);
    }

    /// The characters below U+0100 a `BitClass` holds.
    fn of_bits(bits: &[bool; 256]) -> Self {
        let mut set = Self::default();
        for (c, &present) in (0..).zip(bits) {
            if present {
                set.add(c);
            }
        }
        set
    }

    /// Every code point, surrogates included, the set does not hold.
    fn complement(&self) -> Self {
        let mut ranges = Vec::with_capacity(self.ranges.len() + 1);
        let mut from = 0;
        for &(lo, hi) in &self.ranges {
            if from < lo {
                ranges.push((from, lo - 1));
            }
            from = hi + 1;
        }
        if from <= 0x10FFFF {
            ranges.push((from, 0x10FFFF));
        }
        Self { ranges }
    }

    fn intersection(&self, other: &Self) -> Self {
        let mut ranges = Vec::new();
        let (mut a, mut b) = (0, 0);
        while let (Some(&(lo1, hi1)), Some(&(lo2, hi2))) = (self.ranges.get(a), other.ranges.get(b))
        {
            let (lo, hi) = (lo1.max(lo2), hi1.min(hi2));
            if lo <= hi {
                ranges.push((lo, hi));
            }
            if hi1 < hi2 {
                a += 1;
            } else {
                b += 1;
            }
        }
        Self { ranges }
    }
}

/// `Character.toUpperCase(int)` and `Character.toLowerCase(int)` of `c`.
fn case_of(c: u32) -> (u32, u32) {
    let rows = tables::CASE_MAPPINGS.len() / 3;
    let (mut low, mut high) = (0, rows);
    while low < high {
        let mid = (low + high) / 2;
        let key = tables::CASE_MAPPINGS[3 * mid];
        if key < c {
            low = mid + 1;
        } else if key > c {
            high = mid;
        } else {
            return (
                tables::CASE_MAPPINGS[3 * mid + 1],
                tables::CASE_MAPPINGS[3 * mid + 2],
            );
        }
    }
    (c, c)
}

/// `Character.toUpperCase(int)`.
fn to_upper(c: u32) -> u32 {
    case_of(c).0
}

/// `Character.toLowerCase(int)`.
fn to_lower(c: u32) -> u32 {
    case_of(c).1
}

/// `lower` and every code point `c` with
/// `Character.toLowerCase(Character.toUpperCase(c)) == lower`: what Java's Unicode-case comparison of one character
/// (`SingleU`, and each character of a `SliceU`) accepts.
fn unicode_case_set(lower: u32) -> CharSet {
    let mut set = CharSet::default();
    set.add(lower);
    for row in tables::CASE_MAPPINGS.as_chunks::<3>().0 {
        if to_lower(row[1]) == lower {
            set.add(row[0]);
        }
    }
    set
}

fn is_ascii_alpha(c: u32) -> bool {
    (u32::from(b'a')..=u32::from(b'z')).contains(&c)
        || (u32::from(b'A')..=u32::from(b'Z')).contains(&c)
}

fn is_ascii_digit(c: u32) -> bool {
    (u32::from(b'0')..=u32::from(b'9')).contains(&c)
}

fn is_ascii_alnum(c: u32) -> bool {
    is_ascii_alpha(c) || is_ascii_digit(c)
}

/// `ASCII.isSpace`: space, tab, line feed, vertical tab, form feed, carriage
/// return.
fn is_ascii_space(c: u32) -> bool {
    matches!(c, 0x20 | 0x09 | 0x0A | 0x0B | 0x0C | 0x0D)
}

fn ascii_to_lower(c: u32) -> u32 {
    if (u32::from(b'A')..=u32::from(b'Z')).contains(&c) {
        c + 0x20
    } else {
        c
    }
}

fn ascii_to_upper(c: u32) -> u32 {
    if (u32::from(b'a')..=u32::from(b'z')).contains(&c) {
        c - 0x20
    } else {
        c
    }
}

fn is_hex_digit(c: u32) -> bool {
    char::from_u32(c).is_some_and(|c| c.is_ascii_hexdigit())
}

fn hex_value(c: u32) -> u32 {
    char::from_u32(c)
        .and_then(|c| c.to_digit(16))
        .expect("a hexadecimal digit")
}

fn is_high_surrogate(c: u32) -> bool {
    (0xD800..=0xDBFF).contains(&c)
}

fn is_low_surrogate(c: u32) -> bool {
    (0xDC00..=0xDFFF).contains(&c)
}

/// `Pattern.isSupplementary(int)`: a supplementary character or a surrogate.
fn is_supplementary(c: u32) -> bool {
    c > 0xFFFF || is_high_surrogate(c) || is_low_surrogate(c)
}

const fn ch(c: char) -> u32 {
    c as u32
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

/// The parser state, as `Pattern` keeps it while it compiles.
struct Parser {
    /// The pattern as written, for error messages.
    pattern: String,
    /// The pattern's code points after `\Q…\E` removal, followed by two `0`
    /// sentinels.
    temp: Vec<u32>,
    /// The number of code points before the sentinels.
    pattern_length: usize,
    cursor: usize,
    /// The flags in effect, `Pattern.flags0`.
    flags0: u32,
    /// One more than the number of capturing groups opened so far.
    capturing_group_count: usize,
    named_groups: HashMap<String, usize>,
    /// The `BitClass` of every class parsed: its characters below U+0100.
    bits: Vec<[bool; 256]>,
    /// How many groups and classes enclose the cursor.
    depth: usize,
    /// Java's `hasSupplementary`: whether an attempt to match must not start
    /// inside a surrogate pair.
    has_supplementary: bool,
}

type ParseResult<T> = Result<T, PatternSyntaxError>;

impl Parser {
    fn new(code_points: Vec<u32>) -> Self {
        let mut temp = remove_qe_quoting(&code_points);
        let pattern_length = temp.len();
        temp.extend([0, 0]);
        Self {
            has_supplementary: code_points.iter().any(|&c| is_supplementary(c)),
            pattern: code_points
                .iter()
                .map(|&c| char::from_u32(c).unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect(),
            temp,
            pattern_length,
            cursor: 0,
            flags0: 0,
            capturing_group_count: 1,
            named_groups: HashMap::new(),
            bits: Vec::new(),
            depth: 0,
        }
    }

    fn has(&self, flag: u32) -> bool {
        self.flags0 & flag != 0
    }

    fn error(&self, description: impl Into<String>) -> PatternSyntaxError {
        PatternSyntaxError {
            description: description.into(),
            index: self.cursor as i64 - 1,
            pattern: self.pattern.clone(),
        }
    }

    /// Enters a nested group or class.
    fn enter(&mut self) -> ParseResult<()> {
        self.depth += 1;
        if self.depth > MAX_NESTING {
            return Err(self.error(STACK_OVERFLOW));
        }
        Ok(())
    }

    /// `newCharProperty(CharPredicate)`.
    fn char_property(&mut self, pred: Pred) -> Node {
        self.has_supplementary |= !pred.is_bmp();
        Node::Char(pred)
    }

    /// A class or a property outside a class: `NFCCharProperty` under
    /// `CANON_EQ`.
    fn class_property(&mut self, pred: Pred) -> Node {
        if self.has(CANON_EQ) {
            Node::Canonical(pred)
        } else {
            self.char_property(pred)
        }
    }

    /// The code point at `index`, `0` past the sentinels.
    fn at(&self, index: usize) -> u32 {
        self.temp.get(index).copied().unwrap_or(0)
    }

    /// The code point at the cursor, past whitespace and comments in comments
    /// mode.
    fn peek(&mut self) -> u32 {
        let c = self.at(self.cursor);
        if self.has(COMMENTS) {
            self.peek_past_whitespace(c)
        } else {
            c
        }
    }

    /// The code point at the cursor, past whitespace and comments in comments
    /// mode, consumed.
    fn read(&mut self) -> u32 {
        let c = self.peek();
        self.cursor += 1;
        c
    }

    /// Advances one code point and peeks.
    fn next(&mut self) -> u32 {
        self.cursor += 1;
        self.peek()
    }

    /// Advances one code point and returns the one there, whitespace included.
    fn next_escaped(&mut self) -> u32 {
        self.cursor += 1;
        self.at(self.cursor)
    }

    /// Returns the code point after the cursor, whitespace included, and moves
    /// past it.
    fn skip(&mut self) -> u32 {
        let c = self.at(self.cursor + 1);
        self.cursor += 2;
        c
    }

    fn unread(&mut self) {
        self.cursor -= 1;
    }

    fn peek_past_whitespace(&mut self, mut c: u32) -> u32 {
        while is_ascii_space(c) || c == ch('#') {
            while is_ascii_space(c) {
                self.cursor += 1;
                c = self.at(self.cursor);
            }
            if c == ch('#') {
                c = self.peek_past_line();
            }
        }
        c
    }

    /// Moves past a comment to the line separator that ends it, or to the end.
    fn peek_past_line(&mut self) -> u32 {
        self.cursor += 1;
        let mut c = self.at(self.cursor);
        while c != 0 && !self.is_line_separator(c) {
            self.cursor += 1;
            c = self.at(self.cursor);
        }
        if c == 0 && self.cursor > self.pattern_length {
            self.cursor = self.pattern_length;
            c = self.at(self.cursor);
        }
        c
    }

    fn is_line_separator(&self, c: u32) -> bool {
        if self.has(UNIX_LINES) {
            c == ch('\n')
        } else {
            c == ch('\n') || c == ch('\r') || c | 1 == 0x2029 || c == 0x85
        }
    }

    fn accept(&mut self, expected: char, description: &str) -> ParseResult<()> {
        if self.read() != ch(expected) {
            return Err(self.error(description));
        }
        Ok(())
    }

    fn compile(&mut self) -> ParseResult<Node> {
        let node = self.expr()?;
        if self.cursor != self.pattern_length {
            if self.peek() == ch(')') {
                return Err(self.error("Unmatched closing ')'"));
            }
            if self.cursor == self.pattern_length + 1
                && self.at(self.pattern_length - 1) == ch('\\')
            {
                return Err(self.error("Unescaped trailing backslash"));
            }
            return Err(self.error("Unexpected internal error"));
        }
        Ok(node)
    }

    /// Alternatives separated by `|`.
    fn expr(&mut self) -> ParseResult<Node> {
        let mut branches = Vec::new();
        loop {
            branches.push(self.sequence()?);
            if self.peek() != ch('|') {
                break;
            }
            self.next();
        }
        Ok(if branches.len() == 1 {
            branches.pop().expect("one branch")
        } else {
            Node::Alternation(branches)
        })
    }

    /// The nodes of one alternative, each with its quantifier.
    fn sequence(&mut self) -> ParseResult<Node> {
        let mut nodes = Vec::new();
        loop {
            let c = self.peek();
            let node = match char::from_u32(c).unwrap_or('\u{FFFD}') {
                '(' => match self.group0()? {
                    Some(node) => node,
                    None => continue,
                },
                '[' => {
                    let class = self.clazz(true)?;
                    self.class_property(class)
                }
                '\\' => {
                    let c = self.next_escaped();
                    if c == ch('p') || c == ch('P') {
                        let property = self.property(c == ch('P'))?;
                        self.class_property(property)
                    } else {
                        self.unread();
                        self.atom()?
                    }
                }
                '^' => {
                    self.next();
                    Node::Assertion(if self.has(MULTILINE) {
                        Assertion::Caret {
                            unix: self.has(UNIX_LINES),
                        }
                    } else {
                        Assertion::Begin
                    })
                }
                '$' => {
                    self.next();
                    self.dollar(self.has(MULTILINE))
                }
                '.' => {
                    self.next();
                    // Java's `.` alone lets a match start inside a pair: it
                    // does not go through `newCharProperty`.
                    Node::Char(if self.has(DOTALL) {
                        Pred::wide(&[(0, 0x10FFFF)])
                    } else if self.has(UNIX_LINES) {
                        Pred::chars("\n").not()
                    } else {
                        Pred::chars("\n\r\u{85}\u{2028}\u{2029}").not()
                    })
                }
                '|' | ')' => break,
                ']' | '}' => self.atom()?,
                '?' | '*' | '+' => {
                    self.next();
                    return Err(self.error(format!(
                        "Dangling meta character '{}'",
                        char::from_u32(c).expect("ASCII")
                    )));
                }
                '\0' => {
                    if self.cursor >= self.pattern_length {
                        break;
                    }
                    self.atom()?
                }
                _ => self.atom()?,
            };
            let node = self.closure(node)?;
            nodes.push(node);
        }
        Ok(match nodes.len() {
            0 => Node::Empty,
            1 => nodes.pop().expect("one node"),
            _ => Node::Sequence(nodes),
        })
    }

    /// `$`, or `\Z` when not `multiline`: Java's `Dollar` and `UnixDollar`.
    fn dollar(&self, multiline: bool) -> Node {
        Node::Assertion(Assertion::Dollar {
            unix: self.has(UNIX_LINES),
            multiline,
        })
    }

    /// A run of literal characters, or the one escape at its start that is not
    /// a character.
    fn atom(&mut self) -> ParseResult<Node> {
        let mut buffer: Vec<u32> = Vec::new();
        let mut prev = 0;
        let mut c = self.peek();
        loop {
            match char::from_u32(c).unwrap_or('\u{FFFD}') {
                '*' | '+' | '?' | '{' => {
                    if buffer.len() > 1 {
                        // The quantifier applies to the last character only.
                        self.cursor = prev;
                        buffer.pop();
                    }
                    break;
                }
                '$' | '.' | '^' | '(' | '[' | '|' | ')' => break,
                '\\' => {
                    let escaped = self.next_escaped();
                    if escaped == ch('p') || escaped == ch('P') {
                        if !buffer.is_empty() {
                            self.unread();
                            break;
                        }
                        let property = self.property(escaped == ch('P'))?;
                        return Ok(self.class_property(property));
                    }
                    self.unread();
                    prev = self.cursor;
                    match self.escape(false, buffer.is_empty(), false)? {
                        Escape::Char(value) => {
                            buffer.push(value);
                            c = self.peek();
                            continue;
                        }
                        Escape::Node(node) if buffer.is_empty() => return Ok(node),
                        Escape::Pred(pred) if buffer.is_empty() => {
                            return Ok(self.char_property(pred))
                        }
                        _ => {
                            // Not a character: parsed again on its own.
                            self.cursor = prev;
                            break;
                        }
                    }
                }
                '\0' if self.cursor >= self.pattern_length => break,
                _ => {
                    prev = self.cursor;
                    buffer.push(c);
                    c = self.next();
                }
            }
        }
        Ok(match buffer.len() {
            // As in Java, an empty slice that a quantifier can repeat: the
            // second one of `a{2}{3}` does.
            0 => Node::Slice(buffer, Fold::None),
            1 => {
                let single = self.single(buffer[0]);
                self.char_property(single)
            }
            _ => Node::Slice(
                buffer,
                match (self.has(CASE_INSENSITIVE), self.has(UNICODE_CASE)) {
                    (false, _) => Fold::None,
                    (true, false) => Fold::Ascii,
                    (true, true) => Fold::Unicode,
                },
            ),
        })
    }

    /// A lone literal: Java's `Single`, `SingleI` or `SingleU`.
    fn single(&self, c: u32) -> Pred {
        if self.has(CASE_INSENSITIVE) {
            if self.has(UNICODE_CASE) {
                let upper = to_upper(c);
                let lower = to_lower(upper);
                if upper != lower {
                    return Pred::Set(unicode_case_set(lower), false);
                }
            } else if c < 0x80 && is_ascii_alpha(c) {
                let mut set = CharSet::default();
                set.add(ascii_to_lower(c));
                set.add(ascii_to_upper(c));
                return Pred::Set(set, true);
            }
        }
        let mut set = CharSet::default();
        set.add(c);
        Pred::Set(set, !is_supplementary(c))
    }

    /// A quantifier after `node`, if any.
    fn closure(&mut self, node: Node) -> ParseResult<Node> {
        let c = self.peek();
        let (min, max, open) = match char::from_u32(c).unwrap_or('\u{FFFD}') {
            '?' => (0, 1, false),
            '*' => (0, MAX_REPS, true),
            '+' => (1, MAX_REPS, true),
            '{' => {
                let first = self.at(self.cursor + 1);
                // The error's index is past the character after the brace.
                self.skip();
                if !is_ascii_digit(first) {
                    return Err(self.error("Illegal repetition"));
                }
                let mut digit = first;
                let mut cmin: u64 = 0;
                loop {
                    cmin = cmin * 10 + u64::from(digit - ch('0'));
                    if cmin > u64::from(MAX_REPS) {
                        return Err(self.error("Illegal repetition range"));
                    }
                    digit = self.read();
                    if !is_ascii_digit(digit) {
                        break;
                    }
                }
                let mut cmax = cmin;
                let mut open = false;
                let mut c = digit;
                if c == ch(',') {
                    c = self.read();
                    cmax = u64::from(MAX_REPS);
                    open = c == ch('}');
                    if !open {
                        cmax = 0;
                        while is_ascii_digit(c) {
                            cmax = cmax * 10 + u64::from(c - ch('0'));
                            if cmax > u64::from(MAX_REPS) {
                                return Err(self.error("Illegal repetition range"));
                            }
                            c = self.read();
                        }
                    }
                }
                if c != ch('}') {
                    return Err(self.error("Unclosed counted closure"));
                }
                if cmax < cmin {
                    return Err(self.error("Illegal repetition range"));
                }
                self.unread();
                (cmin as u32, cmax as u32, open)
            }
            _ => return Ok(node),
        };
        let c = self.next();
        let greed = if c == ch('?') {
            self.next();
            Greed::Lazy
        } else if c == ch('+') {
            self.next();
            Greed::Possessive
        } else {
            Greed::Greedy
        };
        Ok(Node::Repeat {
            body: Box::new(node),
            min,
            max,
            greed,
            open,
        })
    }

    /// A parenthesised group, or `None` for a group that only sets flags.
    fn group0(&mut self) -> ParseResult<Option<Node>> {
        self.enter()?;
        let group = self.group_body();
        self.depth -= 1;
        group
    }

    fn group_body(&mut self) -> ParseResult<Option<Node>> {
        let save = self.flags0;
        let mut behind_start = None;
        let kind = if self.next() == ch('?') {
            // The character after the `?`, whitespace included.
            let c = self.skip();
            match char::from_u32(c).unwrap_or('\u{FFFD}') {
                ':' => GroupKind::NonCapturing,
                '=' => GroupKind::LookAhead,
                '!' => GroupKind::NegativeLookAhead,
                '>' => GroupKind::Atomic,
                '<' => {
                    let c = self.read();
                    if c == ch('=') || c == ch('!') {
                        behind_start = Some(self.cursor);
                        GroupKind::LookBehind {
                            negative: c == ch('!'),
                            supplementary: false,
                        }
                    } else {
                        let name = self.group_name(c)?;
                        if self.named_groups.contains_key(&name) {
                            return Err(self.error(format!(
                                "Named capturing group <{name}> is already defined"
                            )));
                        }
                        self.named_groups
                            .insert(name.clone(), self.capturing_group_count);
                        self.capturing_group_count += 1;
                        GroupKind::Named(name)
                    }
                }
                '$' | '@' => return Err(self.error("Unknown group type")),
                _ => {
                    self.unread();
                    self.add_flags();
                    let c = self.read();
                    if c == ch(')') {
                        // Flags alone: they hold until the enclosing group ends.
                        return Ok(None);
                    }
                    if c != ch(':') {
                        return Err(self.error("Unknown inline modifier"));
                    }
                    GroupKind::NonCapturing
                }
            }
        } else {
            self.capturing_group_count += 1;
            GroupKind::Capturing
        };
        let body = self.expr()?;
        let kind = match (kind, behind_start) {
            (GroupKind::LookBehind { negative, .. }, Some(start)) => {
                if !Program::study_look_behind(&body, &self.bits).max_valid {
                    return Err(
                        self.error("Look-behind group does not have an obvious maximum length")
                    );
                }
                GroupKind::LookBehind {
                    negative,
                    supplementary: self.temp[start..self.pattern_length]
                        .iter()
                        .any(|&c| is_supplementary(c)),
                }
            }
            (kind, _) => kind,
        };
        self.accept(')', "Unclosed group")?;
        self.flags0 = save;
        Ok(Some(Node::Group(kind, Box::new(body))))
    }

    /// A group name, `[a-zA-Z][a-zA-Z0-9]*`, from its `first` character on,
    /// and the `>` after it.
    fn group_name(&mut self, first: u32) -> ParseResult<String> {
        if !is_ascii_alpha(first) {
            return Err(self.error("capturing group name does not start with a Latin letter"));
        }
        let mut name = String::new();
        name.push(char::from_u32(first).expect("ASCII"));
        let mut c = self.read();
        while is_ascii_alnum(c) {
            name.push(char::from_u32(c).expect("ASCII"));
            c = self.read();
        }
        if c != ch('>') {
            return Err(self.error("named capturing group is missing trailing '>'"));
        }
        Ok(name)
    }

    /// The flags of `(?idmsuxcU-idmsuxcU)` and `(?idmsuxcU-idmsuxcU:`.
    fn add_flags(&mut self) {
        let mut c = self.peek();
        loop {
            match char::from_u32(c).unwrap_or('\u{FFFD}') {
                '-' => {
                    self.sub_flags();
                    return;
                }
                flag => match flag_bits(flag) {
                    Some(bits) => self.flags0 |= bits,
                    None => return,
                },
            }
            c = self.next();
        }
    }

    fn sub_flags(&mut self) {
        let mut c = self.next();
        loop {
            match flag_bits(char::from_u32(c).unwrap_or('\u{FFFD}')) {
                Some(bits) => self.flags0 &= !bits,
                None => return,
            }
            c = self.next();
        }
    }

    /// An escape, the backslash at the cursor. `is_range` tells one that
    /// bounds a range of a class, where `\v` is the vertical tab alone.
    fn escape(&mut self, in_class: bool, create: bool, is_range: bool) -> ParseResult<Escape> {
        let c = self.skip();
        let unicode = self.has(UNICODE_CHARACTER_CLASS);
        let class = |pred: Pred| Ok(Escape::Pred(pred));
        let unsupported = |parser: &Self| Err(parser.error("Illegal/unsupported escape sequence"));
        match char::from_u32(c).unwrap_or('\u{FFFD}') {
            '0' => return self.octal().map(Escape::Char),
            '1'..='9' => {
                if in_class {
                    return unsupported(self);
                }
                if create {
                    return Ok(Escape::Node(self.reference(c - ch('0'))));
                }
                return Ok(Escape::NotChar);
            }
            'A' if !in_class => return Ok(Escape::Node(Node::Assertion(Assertion::Begin))),
            'B' if !in_class => return Ok(Escape::Node(self.boundary(false))),
            'D' => return class(digit(unicode).not()),
            'G' if !in_class => return Ok(Escape::Node(Node::Assertion(Assertion::LastMatch))),
            'H' => return class(horizontal_space().not()),
            'N' => return self.named_character().map(Escape::Char),
            'R' if !in_class => return Ok(Escape::Node(Node::LineEnding)),
            'S' => return class(space(unicode).not()),
            'V' => return class(vertical_space().not()),
            'W' => return class(word(unicode).not()),
            'X' if !in_class => return Ok(Escape::Node(Node::Grapheme)),
            'Z' if !in_class => return Ok(Escape::Node(self.dollar(false))),
            'a' => return Ok(Escape::Char(0x07)),
            'b' if !in_class => {
                if self.peek() == ch('{') {
                    let after_brace = self.cursor;
                    if self.skip() == ch('g') {
                        if self.read() == ch('}') {
                            return Ok(Escape::Node(Node::Assertion(Assertion::GraphemeBound)));
                        }
                        return unsupported(self);
                    }
                    self.cursor = after_brace;
                }
                return Ok(Escape::Node(self.boundary(true)));
            }
            'c' => return self.control().map(Escape::Char),
            'd' => return class(digit(unicode)),
            'e' => return Ok(Escape::Char(0x1B)),
            'f' => return Ok(Escape::Char(0x0C)),
            'h' => return class(horizontal_space()),
            'k' if !in_class => {
                if self.read() != ch('<') {
                    return Err(self.error("\\k is not followed by '<' for named capturing group"));
                }
                let first = self.read();
                let name = self.group_name(first)?;
                let Some(&group) = self.named_groups.get(&name) else {
                    return Err(
                        self.error(format!("named capturing group <{name}> does not exist"))
                    );
                };
                return Ok(Escape::Node(Node::BackRef {
                    group,
                    casei: self.has(CASE_INSENSITIVE).then_some(self.has(UNICODE_CASE)),
                }));
            }
            'n' => return Ok(Escape::Char(0x0A)),
            'r' => return Ok(Escape::Char(0x0D)),
            's' => return class(space(unicode)),
            't' => return Ok(Escape::Char(0x09)),
            'u' => return self.unicode_escape().map(Escape::Char),
            'v' if is_range => return Ok(Escape::Char(0x0B)),
            'v' => return class(vertical_space()),
            'w' => return class(word(unicode)),
            'x' => return self.hex_escape().map(Escape::Char),
            'z' if !in_class => return Ok(Escape::Node(Node::Assertion(Assertion::End))),
            _ => {}
        }
        if c < 0x80 && is_ascii_alpha(c) {
            return unsupported(self);
        }
        Ok(Escape::Char(c))
    }

    /// `\0n`, `\0nn` or `\0mnn` (`m` at most 3).
    fn octal(&mut self) -> ParseResult<u32> {
        let is_octal = |c: u32| (ch('0')..=ch('7')).contains(&c);
        let n = self.read();
        if is_octal(n) {
            let m = self.read();
            if is_octal(m) {
                let o = self.read();
                if is_octal(o) && n - ch('0') < 4 {
                    return Ok((n - ch('0')) * 64 + (m - ch('0')) * 8 + (o - ch('0')));
                }
                self.unread();
                return Ok((n - ch('0')) * 8 + (m - ch('0')));
            }
            self.unread();
            return Ok(n - ch('0'));
        }
        Err(self.error("Illegal octal escape sequence"))
    }

    /// `\xhh` or `\x{h…h}`.
    fn hex_escape(&mut self) -> ParseResult<u32> {
        let n = self.read();
        if is_hex_digit(n) {
            let m = self.read();
            if is_hex_digit(m) {
                return Ok(hex_value(n) * 16 + hex_value(m));
            }
        } else if n == ch('{') && is_hex_digit(self.peek()) {
            let mut value: u32 = 0;
            loop {
                let c = self.read();
                if !is_hex_digit(c) {
                    if c != ch('}') {
                        return Err(self.error("Unclosed hexadecimal escape sequence"));
                    }
                    return Ok(value);
                }
                value = value * 16 + hex_value(c);
                if value > 0x10FFFF {
                    return Err(self.error("Hexadecimal codepoint is too big"));
                }
            }
        }
        Err(self.error("Illegal hexadecimal escape sequence"))
    }

    /// `\uhhhh`, two of which joined when they spell a surrogate pair.
    fn unicode_escape(&mut self) -> ParseResult<u32> {
        let n = self.uxxxx()?;
        if is_high_surrogate(n) {
            let resume = self.cursor;
            if self.read() == ch('\\') && self.read() == ch('u') {
                let low = self.uxxxx()?;
                if is_low_surrogate(low) {
                    return Ok(0x10000 + ((n - 0xD800) << 10) + (low - 0xDC00));
                }
            }
            self.cursor = resume;
        }
        Ok(n)
    }

    fn uxxxx(&mut self) -> ParseResult<u32> {
        let mut value = 0;
        for _ in 0..4 {
            let c = self.read();
            if !is_hex_digit(c) {
                return Err(self.error("Illegal Unicode escape sequence"));
            }
            value = value * 16 + hex_value(c);
        }
        Ok(value)
    }

    /// `\cX`: the code point of `X` with bit 6 flipped.
    fn control(&mut self) -> ParseResult<u32> {
        if self.cursor < self.pattern_length {
            return Ok(self.read() ^ 64);
        }
        Err(self.error("Illegal control escape sequence"))
    }

    /// `\N{name}`: the code point `Character.codePointOf` finds for the
    /// name between the braces, as written.
    fn named_character(&mut self) -> ParseResult<u32> {
        if self.read() != ch('{') {
            return Err(self.error("Illegal character name escape sequence"));
        }
        let start = self.cursor;
        loop {
            let c = self.read();
            if c == ch('}') {
                break;
            }
            if self.cursor >= self.pattern_length {
                return Err(self.error("Unclosed character name escape sequence"));
            }
        }
        let name: String = self.temp[start..self.cursor - 1]
            .iter()
            .filter_map(|&c| char::from_u32(c))
            .collect();
        code_point_of(&name).ok_or_else(|| self.error(format!("Unknown character name [{name}]")))
    }

    /// `\1`…`\9` and the digits after them that still name an opened group.
    fn reference(&mut self, mut group: u32) -> Node {
        loop {
            let c = self.peek();
            if !is_ascii_digit(c) {
                break;
            }
            let extended = group * 10 + (c - ch('0'));
            if (self.capturing_group_count as u32) - 1 < extended {
                break;
            }
            group = extended;
            self.read();
        }
        Node::BackRef {
            group: group as usize,
            casei: self.has(CASE_INSENSITIVE).then_some(self.has(UNICODE_CASE)),
        }
    }

    /// `\b` (`both`) or `\B`.
    fn boundary(&self, both: bool) -> Node {
        Node::Assertion(Assertion::Bound {
            both,
            unicode: self.has(UNICODE_CHARACTER_CLASS),
        })
    }

    /// `\p` or `\P` and the property after it, the cursor on the `p`.
    fn property(&mut self, complement: bool) -> ParseResult<Pred> {
        let c = self.next();
        let name: String = if c == ch('{') {
            self.next();
            let start = self.cursor;
            loop {
                let c = self.read();
                if c == ch('}') {
                    break;
                }
                if self.cursor > self.pattern_length {
                    return Err(self.error("Unclosed character family"));
                }
            }
            if start + 1 >= self.cursor {
                return Err(self.error("Empty character family"));
            }
            self.temp[start..self.cursor - 1]
                .iter()
                .filter_map(|&c| char::from_u32(c))
                .collect()
        } else {
            self.read();
            char::from_u32(c).map(String::from).unwrap_or_default()
        };
        let pred = self.family(&name)?;
        self.has_supplementary |= complement;
        Ok(if complement { pred.not() } else { pred })
    }

    /// The predicate of a property name, Java's `family`.
    fn family(&self, name: &str) -> ParseResult<Pred> {
        let casei = self.has(CASE_INSENSITIVE);
        if let Some(equals) = name.find('=') {
            let value = &name[equals + 1..];
            let key = name[..equals].to_lowercase();
            let pred = match key.as_str() {
                "sc" | "script" => for_unicode_script(value),
                "blk" | "block" => for_unicode_block(value),
                "gc" | "general_category" => for_property(value, casei),
                _ => None,
            };
            return pred.ok_or_else(|| {
                self.error(format!(
                    "Unknown Unicode property {{name=<{key}>, value=<{value}>}}"
                ))
            });
        }
        let pred = if let Some(block) = name.strip_prefix("In") {
            for_unicode_block(block)
        } else if let Some(short) = name.strip_prefix("Is") {
            for_unicode_property(short, casei)
                .or_else(|| for_property(short, casei))
                .or_else(|| for_unicode_script(short))
        } else {
            let posix = if self.has(UNICODE_CHARACTER_CLASS) {
                for_posix_name(name, casei)
            } else {
                None
            };
            posix.or_else(|| for_property(name, casei))
        };
        pred.ok_or_else(|| self.error(format!("Unknown character property name {{{name}}}")))
    }

    /// A character class, the cursor on its `[`: Java's `clazz`.
    fn clazz(&mut self, consume: bool) -> ParseResult<Pred> {
        self.enter()?;
        let class = self.class_body(consume);
        self.depth -= 1;
        class
    }

    fn class_body(&mut self, consume: bool) -> ParseResult<Pred> {
        let mut prev: Option<Pred> = None;
        let mut curr: Option<Pred> = None;
        let bits = self.bits.len();
        self.bits.push([false; 256]);
        let mut is_neg = false;
        let mut has_bits = false;
        let mut c = self.next();
        if c == ch('^') && self.at(self.cursor - 1) == ch('[') {
            c = self.next();
            is_neg = true;
        }
        loop {
            match char::from_u32(c).unwrap_or('\u{FFFD}') {
                '[' => {
                    let nested = self.clazz(true)?;
                    curr = Some(nested.clone());
                    prev = Some(match prev {
                        None => nested,
                        Some(p) => p.union(nested),
                    });
                    c = self.peek();
                    continue;
                }
                '&' => {
                    c = self.next();
                    if c == ch('&') {
                        c = self.next();
                        let mut right: Option<Pred> = None;
                        while c != ch(']') && c != ch('&') {
                            let operand = if c == ch('[') {
                                self.clazz(true)?
                            } else {
                                self.unread();
                                self.clazz(false)?
                            };
                            right = Some(match right {
                                None => operand,
                                Some(r) => r.union(operand),
                            });
                            c = self.peek();
                        }
                        if has_bits {
                            match prev.take() {
                                None => {
                                    prev = Some(Pred::Bits(bits));
                                    curr = Some(Pred::Bits(bits));
                                }
                                Some(p) => prev = Some(p.union(Pred::Bits(bits))),
                            }
                            has_bits = false;
                        }
                        if let Some(r) = &right {
                            curr = Some(r.clone());
                        }
                        match prev.take() {
                            None => match right {
                                None => return Err(self.error("Bad class syntax")),
                                Some(r) => prev = Some(r),
                            },
                            Some(p) => match &curr {
                                None => return Err(self.error("Bad intersection syntax")),
                                Some(cur) => prev = Some(p.and(cur.clone())),
                            },
                        }
                        continue;
                    }
                    // A literal `&`.
                    self.unread();
                }
                '\0' if self.cursor >= self.pattern_length => {
                    return Err(self.error("Unclosed character class"));
                }
                ']' if prev.is_some() || has_bits => {
                    if consume {
                        self.next();
                    }
                    let result = match prev {
                        None => Pred::Bits(bits),
                        Some(p) if has_bits => p.union(Pred::Bits(bits)),
                        Some(p) => p,
                    };
                    return Ok(if is_neg { result.not() } else { result });
                }
                // A `]` first in the class, and any other character, is a
                // member.
                _ => {}
            }
            curr = self.range(bits)?;
            match &curr {
                None => has_bits = true,
                Some(cur) => {
                    prev = Some(match prev {
                        None => cur.clone(),
                        Some(p) => p.union(cur.clone()),
                    });
                }
            }
            c = self.peek();
        }
    }

    /// One member of a class: a character, a range, an escape or a property;
    /// `None` when the character went into the class's `bits`.
    fn range(&mut self, bits: usize) -> ParseResult<Option<Pred>> {
        let mut c = self.peek();
        if c == ch('\\') {
            c = self.next_escaped();
            if c == ch('p') || c == ch('P') {
                return self.property(c == ch('P')).map(Some);
            }
            let is_range = self.at(self.cursor + 1) == ch('-');
            self.unread();
            match self.escape(true, true, is_range)? {
                Escape::Char(value) => c = value,
                Escape::Pred(pred) => return Ok(Some(pred)),
                Escape::Node(_) | Escape::NotChar => {
                    return Err(self.error("Illegal/unsupported escape sequence"))
                }
            }
        } else {
            self.next();
        }
        if self.peek() == ch('-') {
            let end_range = self.at(self.cursor + 1);
            if end_range == ch('[') {
                return Ok(self.bits_or_single(bits, c));
            }
            if end_range != ch(']') {
                self.next();
                let mut m = self.peek();
                if m == ch('\\') {
                    m = match self.escape(true, false, true)? {
                        Escape::Char(value) => value,
                        _ => return Err(self.error("Illegal character range")),
                    };
                } else {
                    self.next();
                }
                if m < c {
                    return Err(self.error("Illegal character range"));
                }
                return Ok(Some(self.char_range(c, m)));
            }
        }
        Ok(self.bits_or_single(bits, c))
    }

    /// Adds `c` to the class's `bits` when it is below U+0100 and its case
    /// partners are too, else returns its own predicate.
    fn bits_or_single(&mut self, bits: usize, c: u32) -> Option<Pred> {
        let unicode_casei = self.has(CASE_INSENSITIVE) && self.has(UNICODE_CASE);
        let partner_outside = matches!(
            c,
            0xFF | 0xB5 | 0x49 | 0x69 | 0x53 | 0x73 | 0x4B | 0x6B | 0xC5 | 0xE5
        );
        if c < 256 && !(unicode_casei && partner_outside) {
            let mut members = vec![c];
            if self.has(CASE_INSENSITIVE) {
                if c < 0x80 {
                    members.extend([ascii_to_upper(c), ascii_to_lower(c)]);
                } else if self.has(UNICODE_CASE) {
                    members.extend([to_lower(c), to_upper(c)]);
                }
            }
            for member in members {
                // The partners of the characters below U+0100 not excluded
                // above are below U+0100 too.
                if let Some(slot) = self.bits[bits].get_mut(member as usize) {
                    *slot = true;
                }
            }
            return None;
        }
        Some(self.single(c))
    }

    /// The range `lo-hi` of a class: Java's `Range`, `CIRange` or `CIRangeU`.
    fn char_range(&self, lo: u32, hi: u32) -> Pred {
        let mut set = CharSet::default();
        set.add_range(lo, hi);
        if self.has(CASE_INSENSITIVE) {
            let in_range = |c: u32| (lo..=hi).contains(&c);
            if self.has(UNICODE_CASE) {
                for row in tables::CASE_MAPPINGS.as_chunks::<3>().0 {
                    let upper = row[1];
                    if in_range(upper) || in_range(to_lower(upper)) {
                        set.add(row[0]);
                    }
                }
            } else {
                for c in (0..0x80).filter(|&c| is_ascii_alpha(c)) {
                    if in_range(ascii_to_upper(c)) || in_range(ascii_to_lower(c)) {
                        set.add(c);
                    }
                }
            }
        }
        // Java's `Range` on one side of the surrogates is a `BmpCharPredicate`.
        let bmp = hi < 0xD800 || lo > 0xDFFF && hi < 0x10000;
        Pred::Set(set, bmp && !self.has(CASE_INSENSITIVE))
    }
}

/// Whether `fancy-regex` and `java.util.regex` find the same matches, with
/// the same groups, for `node` over an input without surrogates.
/// `repeated` tells a node inside a repetition, and `behind` one inside a
/// look-behind.
///
/// Both engines try the ways of a pattern in the same order (alternatives
/// from left to right, a greedy repetition's longest way first, a lazy one's
/// shortest) and keep the first that matches, so they agree wherever a
/// construct has the same ways in both. The constructs accepted here do:
///
/// * a character, a slice, an alternative and an anchor or a boundary, whose
///   conditions the translation spells out; characters are units in such an
///   input, so no position exists in one engine only;
/// * a group, except a capturing group that Java captures outside the order
///   above: inside a look-around, an atomic group or a possessive repetition,
///   Java keeps what it captured when the rest of the pattern then fails;
/// * a look-behind whose repetitions are short, so that the bounds Java
///   computes for its length do not wrap, and where a part `fancy-regex`
///   runs by itself stands only in a branch of one length: beside a part of
///   varying length `fancy-regex` tries a single length (`(?<=(?<=b)b?)`
///   matches after `bb` alone, where Java also matches after `b`);
/// * a repetition of a body that cannot match the empty string: Java's rule
///   for an empty iteration then never applies. Java gives an atomic group,
///   an iteration of a possessive repetition, and the iterations of a group
///   with one way at each position no second way, which are the ways the
///   translation leaves too — except for a possessive minimum above one,
///   whose first iterations the translation could give back. A greedy
///   capturing repetition inside another repetition is left out: once the
///   rest has matched, Java writes its group again, over later iterations.
///   So is a repeated group with one way at each position that holds another
///   capturing group: Java's `GroupCurly` gives back iterations of its own
///   group only, and the inner group keeps what a dropped iteration captured
///   (`((.)b)*.b` over `abab` leaves group 2 at the second `a`).
///
/// `\R`, `\X`, `\G`, `\b{g}`, back references and the classes of `CANON_EQ`
/// run on the units engine alone.
fn same_in_fancy_regex(node: &Node, repeated: bool, behind: bool) -> bool {
    match node {
        Node::Empty | Node::Char(_) | Node::Slice(..) => true,
        Node::Canonical(_) | Node::BackRef { .. } | Node::LineEnding | Node::Grapheme => false,
        Node::Assertion(assertion) => {
            !matches!(assertion, Assertion::LastMatch | Assertion::GraphemeBound)
        }
        Node::Sequence(nodes) | Node::Alternation(nodes) => nodes
            .iter()
            .all(|node| same_in_fancy_regex(node, repeated, behind)),
        Node::Group(kind, body) => match kind {
            GroupKind::Capturing | GroupKind::Named(_) | GroupKind::NonCapturing => {
                same_in_fancy_regex(body, repeated, behind)
            }
            GroupKind::Atomic | GroupKind::LookAhead | GroupKind::NegativeLookAhead => {
                !contains_capture(body) && same_in_fancy_regex(body, repeated, behind)
            }
            GroupKind::LookBehind { .. } => {
                !contains_capture(body)
                    && looks_behind_alike(body)
                    && same_in_fancy_regex(body, repeated, true)
            }
        },
        Node::Repeat {
            body,
            min,
            max,
            greed,
            ..
        } => {
            let capturing = matches!(
                **body,
                Node::Group(GroupKind::Capturing | GroupKind::Named(_), _)
            );
            *max > 0
                && !matches_empty(body)
                && !(behind && *max > MAX_REPEAT_BEHIND)
                && (*greed != Greed::Possessive || *min <= 1 && !contains_capture(body))
                && !(repeated && capturing && *greed == Greed::Greedy && min < max)
                && !keeps_dropped_captures(body, *min, *max)
                && same_in_fancy_regex(body, true, behind)
        }
    }
}

/// Whether each branch of a look-behind has one length or holds nothing
/// `fancy-regex` runs outside its automaton.
fn looks_behind_alike(body: &Node) -> bool {
    match body {
        Node::Alternation(nodes) => nodes.iter().all(looks_behind_alike),
        Node::Group(GroupKind::NonCapturing, body) => looks_behind_alike(body),
        Node::Sequence(nodes) if nodes.len() == 1 => looks_behind_alike(&nodes[0]),
        _ => !runs_alone(body) || fixed_length(body).is_some(),
    }
}

/// Whether the translation of `node` holds a look-around or an atomic group.
fn runs_alone(node: &Node) -> bool {
    match node {
        Node::Assertion(assertion) => !matches!(assertion, Assertion::Begin | Assertion::End),
        Node::Group(kind, body) => {
            !matches!(
                kind,
                GroupKind::Capturing | GroupKind::Named(_) | GroupKind::NonCapturing
            ) || runs_alone(body)
        }
        Node::Repeat { body, greed, .. } => *greed == Greed::Possessive || runs_alone(body),
        Node::Sequence(nodes) | Node::Alternation(nodes) => nodes.iter().any(runs_alone),
        _ => false,
    }
}

/// The number of characters `node` matches, when it always matches as many.
fn fixed_length(node: &Node) -> Option<u64> {
    match node {
        Node::Empty | Node::Assertion(_) => Some(0),
        Node::Char(_) => Some(1),
        Node::Slice(chars, _) => Some(chars.len() as u64),
        Node::Sequence(nodes) => nodes.iter().map(fixed_length).sum(),
        Node::Alternation(nodes) => {
            let mut lengths = nodes.iter().map(fixed_length);
            let first = lengths.next()??;
            lengths.all(|length| length == Some(first)).then_some(first)
        }
        Node::Group(
            GroupKind::LookAhead | GroupKind::NegativeLookAhead | GroupKind::LookBehind { .. },
            _,
        ) => Some(0),
        Node::Group(_, body) => fixed_length(body),
        Node::Repeat { body, min, max, .. } => fixed_length(body)?
            .checked_mul(u64::from(*min))
            .filter(|_| min == max),
        Node::BackRef { .. } | Node::Canonical(_) | Node::LineEnding | Node::Grapheme => None,
    }
}

/// Whether a repetition of `body` runs as Java's `GroupCurly` and holds a
/// capturing group besides `body` itself.
fn keeps_dropped_captures(body: &Node, min: u32, max: u32) -> bool {
    match body {
        Node::Group(_, inner) => (min, max) != (0, 1) && contains_capture(inner) && one_way(inner),
        _ => false,
    }
}

/// Whether `Node.study` finds `node` deterministic: it matches in one way at
/// each position. The constructs [`same_in_fancy_regex`] refuses are not told
/// apart.
fn one_way(node: &Node) -> bool {
    match node {
        Node::Sequence(nodes) => nodes.iter().all(one_way),
        Node::Alternation(nodes) => nodes.len() < 2 && nodes.iter().all(one_way),
        Node::Group(
            GroupKind::LookAhead | GroupKind::NegativeLookAhead | GroupKind::LookBehind { .. },
            _,
        ) => true,
        Node::Group(_, body) => one_way(body),
        Node::Repeat { body, min, max, .. } => min == max && one_way(body),
        _ => true,
    }
}

/// The longest repetition inside a look-behind that `fancy-regex` runs.
const MAX_REPEAT_BEHIND: u32 = 255;

/// Whether `node` can match the empty string: a repetition of it can have an
/// empty iteration.
fn matches_empty(node: &Node) -> bool {
    match node {
        Node::Empty | Node::Assertion(_) | Node::BackRef { .. } => true,
        Node::Slice(chars, _) => chars.is_empty(),
        Node::Char(_) | Node::Canonical(_) | Node::LineEnding | Node::Grapheme => false,
        Node::Group(
            GroupKind::LookAhead | GroupKind::NegativeLookAhead | GroupKind::LookBehind { .. },
            _,
        ) => true,
        Node::Group(_, body) => matches_empty(body),
        Node::Sequence(nodes) => nodes.iter().all(matches_empty),
        Node::Alternation(nodes) => nodes.iter().any(matches_empty),
        Node::Repeat { body, min, .. } => *min == 0 || matches_empty(body),
    }
}

/// The characters one character of a slice accepts: Java's `Slice`, `SliceI`
/// or `SliceU`.
fn slice_char(c: u32, fold: Fold) -> CharSet {
    let mut set = CharSet::default();
    match fold {
        Fold::None => {}
        Fold::Ascii => {
            set.add(ascii_to_lower(c));
            set.add(ascii_to_upper(c));
        }
        Fold::Unicode => return unicode_case_set(to_lower(to_upper(c))),
    }
    set.add(c);
    set
}

/// Whether `node` holds a capturing group.
fn contains_capture(node: &Node) -> bool {
    match node {
        Node::Group(GroupKind::Capturing | GroupKind::Named(_), _) => true,
        Node::Group(_, body) | Node::Repeat { body, .. } => contains_capture(body),
        Node::Sequence(nodes) | Node::Alternation(nodes) => nodes.iter().any(contains_capture),
        _ => false,
    }
}

/// What an escape stands for.
enum Escape {
    Char(u32),
    Pred(Pred),
    Node(Node),
    /// An escape that is not a character, met where only characters are
    /// collected; it is parsed again on its own.
    NotChar,
}

/// The flag bits an inline flag letter sets or clears.
fn flag_bits(flag: char) -> Option<u32> {
    Some(match flag {
        'i' => CASE_INSENSITIVE,
        'm' => MULTILINE,
        's' => DOTALL,
        'd' => UNIX_LINES,
        'u' => UNICODE_CASE,
        'c' => CANON_EQ,
        'x' => COMMENTS,
        'U' => UNICODE_CHARACTER_CLASS | UNICODE_CASE,
        _ => return None,
    })
}

/// Removes `\Q…\E` quoting, Java's `RemoveQEQuoting`: a quoted letter or
/// character outside ASCII stays as it is, a digit that opens a quote becomes
/// a hexadecimal escape, so that it never continues an escape before the
/// quote, and any other quoted character is preceded by a backslash. The
/// parser reads each as a literal, and the index of a syntax error counts the
/// characters of this result, as Java's does.
fn remove_qe_quoting(src: &[u32]) -> Vec<u32> {
    let len = src.len();
    let mut i = 0;
    while i + 1 < len {
        if src[i] == ch('\\') {
            if src[i + 1] == ch('Q') {
                break;
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    if i + 1 >= len {
        return src.to_vec();
    }
    let mut out = src[..i].to_vec();
    i += 2;
    let mut in_quote = true;
    let mut begin_quote = true;
    while i < len {
        let c = src[i];
        i += 1;
        if c > 0x7F || is_ascii_alpha(c) {
            out.push(c);
        } else if is_ascii_digit(c) {
            if begin_quote {
                out.extend([ch('\\'), ch('x'), ch('3')]);
            }
            out.push(c);
        } else if c != ch('\\') {
            if in_quote {
                out.push(ch('\\'));
            }
            out.push(c);
        } else if in_quote {
            if src.get(i) == Some(&ch('E')) {
                i += 1;
                in_quote = false;
            } else {
                out.extend([ch('\\'), ch('\\')]);
            }
        } else if src.get(i) == Some(&ch('Q')) {
            i += 1;
            in_quote = true;
            begin_quote = true;
            continue;
        } else {
            out.push(c);
            if let Some(&next) = src.get(i) {
                out.push(next);
                i += 1;
            }
        }
        begin_quote = false;
    }
    out
}

// ---------------------------------------------------------------------------
// The predefined classes and the properties
// ---------------------------------------------------------------------------

/// `\d`: ASCII digits, or `\p{IsDigit}` under `UNICODE_CHARACTER_CLASS`.
fn digit(unicode: bool) -> Pred {
    if unicode {
        Pred::class(r"[\p{gc=Nd}]")
    } else {
        Pred::ranges(&[(0x30, 0x39)])
    }
}

/// `\s`: `[ \t\n\x0B\f\r]`, or `\p{IsWhite_Space}` under
/// `UNICODE_CHARACTER_CLASS`.
fn space(unicode: bool) -> Pred {
    if unicode {
        Pred::class(r"[\p{White_Space}]")
    } else {
        Pred::chars(" \t\n\u{b}\u{c}\r")
    }
}

/// `\w`: `[a-zA-Z_0-9]`, or Java's Unicode word characters under
/// `UNICODE_CHARACTER_CLASS`.
fn word(unicode: bool) -> Pred {
    if unicode {
        Pred::class(
            r"[\p{Alphabetic}\p{gc=Mn}\p{gc=Me}\p{gc=Mc}\p{gc=Nd}\p{gc=Pc}\p{Join_Control}]",
        )
    } else {
        Pred::ranges(&[(0x30, 0x39), (0x41, 0x5A), (0x5F, 0x5F), (0x61, 0x7A)])
    }
}

/// `\h`, horizontal whitespace.
fn horizontal_space() -> Pred {
    Pred::ranges(&[
        (0x09, 0x09),
        (0x20, 0x20),
        (0xA0, 0xA0),
        (0x1680, 0x1680),
        (0x180E, 0x180E),
        (0x2000, 0x200A),
        (0x202F, 0x202F),
        (0x205F, 0x205F),
        (0x3000, 0x3000),
    ])
}

/// `\v`, vertical whitespace.
fn vertical_space() -> Pred {
    Pred::ranges(&[(0x0A, 0x0D), (0x85, 0x85), (0x2028, 0x2029)])
}

/// `Character.isIdentifierIgnorable`.
fn identifier_ignorable() -> Pred {
    Pred::class(r"[\x{0}-\x{8}\x{E}-\x{1B}\x{7F}-\x{9F}\p{gc=Cf}]")
}

/// The general categories, the POSIX classes, `all` and the
/// `java.lang.Character` classes, with Java's names: `CharPredicates.forProperty`.
fn for_property(name: &str, casei: bool) -> Option<Pred> {
    const CATEGORIES: &[&str] = &[
        "Cn", "Lu", "Ll", "Lt", "Lm", "Lo", "Mn", "Me", "Mc", "Nd", "Nl", "No", "Zs", "Zl", "Zp",
        "Cc", "Cf", "Co", "Cs", "Pd", "Ps", "Pe", "Pc", "Po", "Sm", "Sc", "Sk", "So", "Pi", "Pf",
        "L", "M", "N", "Z", "C", "P", "S", "LC",
    ];
    if CATEGORIES.contains(&name) {
        if casei && matches!(name, "Lu" | "Ll" | "Lt") {
            return Some(Pred::class(r"[\p{gc=Lu}\p{gc=Ll}\p{gc=Lt}]"));
        }
        if name == "Cs" {
            // `regex-syntax` has no surrogate code point.
            return Some(Pred::wide(&[SURROGATES]));
        }
        return Some(Pred::Class(format!(r"[\p{{gc={name}}}]")));
    }
    Some(match name {
        "LD" => Pred::class(r"[\p{gc=L}\p{gc=Nd}]"),
        "L1" => Pred::ranges(&[(0, 0xFF)]),
        "all" => Pred::wide(&[(0, 0x10FFFF)]),
        "ASCII" => Pred::ranges(&[(0, 0x7F)]),
        "Alnum" => Pred::ranges(&[(0x30, 0x39), (0x41, 0x5A), (0x61, 0x7A)]),
        "Alpha" => Pred::ranges(&[(0x41, 0x5A), (0x61, 0x7A)]),
        "Blank" => Pred::chars(" \t"),
        "Cntrl" => Pred::ranges(&[(0, 0x1F), (0x7F, 0x7F)]),
        "Digit" => Pred::ranges(&[(0x30, 0x39)]),
        "Graph" => Pred::ranges(&[(0x21, 0x7E)]),
        "Lower" if casei => Pred::ranges(&[(0x41, 0x5A), (0x61, 0x7A)]),
        "Lower" => Pred::ranges(&[(0x61, 0x7A)]),
        "Print" => Pred::ranges(&[(0x20, 0x7E)]),
        "Punct" => Pred::chars("!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~"),
        "Space" => Pred::chars(" \t\n\u{b}\u{c}\r"),
        "Upper" if casei => Pred::ranges(&[(0x41, 0x5A), (0x61, 0x7A)]),
        "Upper" => Pred::ranges(&[(0x41, 0x5A)]),
        "XDigit" => Pred::ranges(&[(0x30, 0x39), (0x41, 0x46), (0x61, 0x66)]),
        "javaLowerCase" if casei => Pred::class(r"[\p{Lowercase}\p{Uppercase}\p{gc=Lt}]"),
        "javaLowerCase" => Pred::class(r"[\p{Lowercase}]"),
        "javaUpperCase" if casei => Pred::class(r"[\p{Lowercase}\p{Uppercase}\p{gc=Lt}]"),
        "javaUpperCase" => Pred::class(r"[\p{Uppercase}]"),
        "javaAlphabetic" => Pred::class(r"[\p{Alphabetic}]"),
        "javaIdeographic" => Pred::class(r"[\p{Ideographic}]"),
        "javaTitleCase" if casei => Pred::class(r"[\p{Lowercase}\p{Uppercase}\p{gc=Lt}]"),
        "javaTitleCase" => Pred::class(r"[\p{gc=Lt}]"),
        "javaDigit" => Pred::class(r"[\p{gc=Nd}]"),
        "javaDefined" => Pred::class(r"[\p{gc=Cn}]").not(),
        "javaLetter" => Pred::class(r"[\p{gc=L}]"),
        "javaLetterOrDigit" => Pred::class(r"[\p{gc=L}\p{gc=Nd}]"),
        "javaJavaIdentifierStart" => Pred::class(r"[\p{gc=L}\p{gc=Nl}\p{gc=Sc}\p{gc=Pc}]"),
        "javaJavaIdentifierPart" => Pred::class(
            r"[\p{gc=L}\p{gc=Sc}\p{gc=Pc}\p{gc=Nd}\p{gc=Nl}\p{gc=Mc}\p{gc=Mn}]",
        )
        .union(identifier_ignorable()),
        "javaUnicodeIdentifierStart" => {
            Pred::class(r"[\p{gc=L}\p{gc=Nl}\p{Other_ID_Start}]")
        }
        "javaUnicodeIdentifierPart" => Pred::class(
            r"[\p{gc=L}\p{gc=Pc}\p{gc=Nd}\p{gc=Nl}\p{gc=Mc}\p{gc=Mn}\p{Other_ID_Start}\p{Other_ID_Continue}]",
        )
        .union(identifier_ignorable()),
        "javaIdentifierIgnorable" => identifier_ignorable(),
        "javaSpaceChar" => Pred::class(r"[\p{gc=Zs}\p{gc=Zl}\p{gc=Zp}]"),
        "javaWhitespace" => Pred::class(
            r"[[\p{gc=Zs}\p{gc=Zl}\p{gc=Zp}--[\x{A0}\x{2007}\x{202F}]]\x{9}-\x{D}\x{1C}-\x{1F}]",
        ),
        "javaISOControl" => Pred::wide(&[(0, 0x1F), (0x7F, 0x9F)]),
        "javaMirrored" => Pred::class(r"[\p{Bidi_Mirrored}]"),
        _ => return None,
    })
}

/// The binary properties `\p{IsName}` accepts, and the POSIX classes as
/// `UNICODE_CHARACTER_CLASS` reads them, the name compared upper-cased:
/// `CharPredicates.forUnicodeProperty`.
fn for_unicode_property(name: &str, casei: bool) -> Option<Pred> {
    let cased = || Pred::class(r"[\p{Lowercase}\p{Uppercase}\p{gc=Lt}]");
    Some(match name.to_uppercase().as_str() {
        "ALPHABETIC" => Pred::class(r"[\p{Alphabetic}]"),
        "ASSIGNED" => Pred::class(r"[\p{gc=Cn}]").not(),
        "CONTROL" => Pred::class(r"[\p{gc=Cc}]"),
        "EMOJI" => Pred::class(r"[\p{Emoji}]"),
        "EMOJI_PRESENTATION" => Pred::class(r"[\p{Emoji_Presentation}]"),
        "EMOJI_MODIFIER" => Pred::class(r"[\p{Emoji_Modifier}]"),
        "EMOJI_MODIFIER_BASE" => Pred::class(r"[\p{Emoji_Modifier_Base}]"),
        "EMOJI_COMPONENT" => Pred::class(r"[\p{Emoji_Component}]"),
        "EXTENDED_PICTOGRAPHIC" => Pred::class(r"[\p{Extended_Pictographic}]"),
        "HEXDIGIT" | "HEX_DIGIT" => Pred::class(r"[\p{gc=Nd}\p{Hex_Digit}]"),
        "IDEOGRAPHIC" => Pred::class(r"[\p{Ideographic}]"),
        "JOINCONTROL" | "JOIN_CONTROL" => Pred::class(r"[\p{Join_Control}]"),
        "LETTER" => Pred::class(r"[\p{gc=L}]"),
        "LOWERCASE" if casei => cased(),
        "LOWERCASE" => Pred::class(r"[\p{Lowercase}]"),
        "NONCHARACTERCODEPOINT" | "NONCHARACTER_CODE_POINT" => {
            Pred::class(r"[\p{Noncharacter_Code_Point}]")
        }
        "TITLECASE" if casei => cased(),
        "TITLECASE" => Pred::class(r"[\p{gc=Lt}]"),
        "PUNCTUATION" => Pred::class(r"[\p{gc=P}]"),
        "UPPERCASE" if casei => cased(),
        "UPPERCASE" => Pred::class(r"[\p{Uppercase}]"),
        "WHITESPACE" | "WHITE_SPACE" => Pred::class(r"[\p{White_Space}]"),
        "WORD" => word(true),
        // The POSIX names, as `UNICODE_CHARACTER_CLASS` reads them.
        _ => return for_posix_name(name, casei),
    })
}

/// The POSIX classes under `UNICODE_CHARACTER_CLASS`, the name compared
/// upper-cased: `CharPredicates.forPOSIXName`.
fn for_posix_name(name: &str, casei: bool) -> Option<Pred> {
    // `[^\p{IsWhite_Space}\p{gc=Cc}\p{gc=Cs}\p{gc=Cn}]`.
    let graph = || {
        Pred::class(r"[\p{White_Space}\p{gc=Cc}\p{gc=Cn}]")
            .union(Pred::wide(&[SURROGATES]))
            .not()
    };
    let blank = || Pred::class(r"[\p{White_Space}--[\p{gc=Zl}\p{gc=Zp}\x{A}-\x{D}\x{85}]]");
    Some(match name.to_uppercase().as_str() {
        "ALPHA" => Pred::class(r"[\p{Alphabetic}]"),
        "LOWER" | "UPPER" if casei => Pred::class(r"[\p{Lowercase}\p{Uppercase}\p{gc=Lt}]"),
        "LOWER" => Pred::class(r"[\p{Lowercase}]"),
        "UPPER" => Pred::class(r"[\p{Uppercase}]"),
        "SPACE" => Pred::class(r"[\p{White_Space}]"),
        "PUNCT" => Pred::class(r"[\p{gc=P}]"),
        "XDIGIT" => Pred::class(r"[\p{gc=Nd}\p{Hex_Digit}]"),
        "ALNUM" => Pred::class(r"[\p{Alphabetic}\p{gc=Nd}]"),
        "CNTRL" => Pred::class(r"[\p{gc=Cc}]"),
        "DIGIT" => Pred::class(r"[\p{gc=Nd}]"),
        "BLANK" => blank(),
        "GRAPH" => graph(),
        "PRINT" => graph()
            .union(blank())
            .and(Pred::class(r"[\p{gc=Cc}]").not()),
        _ => return None,
    })
}

/// A script by the name of its `Character.UnicodeScript` constant or by its
/// alias, compared upper-cased: `CharPredicates.forUnicodeScript`.
fn for_unicode_script(name: &str) -> Option<Pred> {
    let upper = name.to_uppercase();
    tables::SCRIPTS
        .iter()
        .find(|(constant, alias)| *constant == upper || *alias == upper)
        .map(|(constant, _)| {
            if *constant == "UNKNOWN" {
                // `Zzzz`: the code points no script claims.
                let all: String = tables::SCRIPTS
                    .iter()
                    .filter(|(c, _)| *c != "UNKNOWN")
                    .map(|(c, _)| format!(r"\p{{sc={c}}}"))
                    .collect();
                Pred::Class(format!("[{all}]")).not()
            } else {
                Pred::Class(format!(r"[\p{{sc={constant}}}]"))
            }
        })
}

/// A block by any of the names `Character.UnicodeBlock.forName` accepts,
/// compared upper-cased: `CharPredicates.forUnicodeBlock`.
fn for_unicode_block(name: &str) -> Option<Pred> {
    let upper = name.to_uppercase();
    tables::BLOCKS
        .iter()
        .find(|(_, _, constant, names)| {
            *constant == upper
                || names
                    .iter()
                    .any(|n| *n == upper || n.replace(' ', "") == upper)
        })
        .map(|&(lo, hi, _, _)| Pred::wide(&[(lo, hi)]))
}

// ---------------------------------------------------------------------------
// Character names
// ---------------------------------------------------------------------------

/// The value of one symbol of [`names`]: `#` is 0, `~` is 91.
fn name_symbol(byte: u8) -> usize {
    usize::from(byte - b'#')
}

/// The words of [`names::NAME_WORDS`], decoded on first use.
fn name_words() -> &'static [String] {
    static WORDS: OnceLock<Vec<String>> = OnceLock::new();
    WORDS.get_or_init(|| {
        let mut words: Vec<String> = Vec::new();
        for line in names::NAME_WORDS.lines().filter(|line| !line.is_empty()) {
            let shared = name_symbol(line.as_bytes()[0]);
            let mut word = words.last().map_or("", |w| &w[..shared]).to_string();
            word.push_str(&line[1..]);
            words.push(word);
        }
        words
    })
}

/// The next word index of a line of [`names::NAMES`], at `*at`.
fn next_word_index(line: &[u8], at: &mut usize) -> usize {
    let lead = name_symbol(line[*at]);
    *at += 1;
    if lead < 40 {
        return lead;
    }
    if lead < 80 {
        let index = 40 + (lead - 40) * 92 + name_symbol(line[*at]);
        *at += 1;
        return index;
    }
    let index =
        3720 + (lead - 80) * 92 * 92 + name_symbol(line[*at]) * 92 + name_symbol(line[*at + 1]);
    *at += 2;
    index
}

/// The code point whose `Character.getName` is `name`, upper-case, among the
/// names [`names`] holds.
fn named_code_point(name: &str) -> Option<u32> {
    let words = name_words();
    let query = name
        .split(' ')
        .map(|word| words.binary_search_by(|w| w.as_str().cmp(word)).ok())
        .collect::<Option<Vec<usize>>>()?;
    let mut code_points = names::NAMED_RUNS
        .iter()
        .flat_map(|&(first, count)| first..first + count);
    let mut current: Vec<usize> = Vec::new();
    for line in names::NAMES.lines().filter(|line| !line.is_empty()) {
        let code_point = code_points.next()?;
        let bytes = line.as_bytes();
        current.truncate(name_symbol(bytes[0]));
        let mut at = 1;
        while at < bytes.len() {
            current.push(next_word_index(bytes, &mut at));
        }
        if current == query {
            return Some(code_point);
        }
    }
    None
}

/// `Character.codePointOf(name)`, `None` where it throws: the name, without
/// the characters up to U+0020 around it (`String.trim`) and upper-cased, is
/// either a name `Character.getName` gives, or the algorithmic name of an
/// assigned code point without one — its block's constant with `_` read as a
/// space, a space, and the code point in upper-case hexadecimal with no
/// leading zero — observed on the JDK.
fn code_point_of(name: &str) -> Option<u32> {
    let name = name.trim_matches(|c: char| c <= ' ').to_uppercase();
    if let Some(code_point) = named_code_point(&name) {
        return Some(code_point);
    }
    let (block, hex) = name.rsplit_once(' ')?;
    let code_point = u32::from_str_radix(hex, 16).ok()?;
    let algorithmic = names::ALGORITHMIC_NAMES
        .iter()
        .any(|&(lo, hi)| (lo..=hi).contains(&code_point));
    let &(_, _, constant, _) = tables::BLOCKS
        .iter()
        .find(|&&(lo, hi, _, _)| (lo..=hi).contains(&code_point))?;
    (algorithmic && constant.replace('_', " ") == block && format!("{code_point:X}") == hex)
        .then_some(code_point)
}

// ---------------------------------------------------------------------------
// Emitter
// ---------------------------------------------------------------------------

/// Writes the parsed pattern in `fancy-regex` syntax, for the patterns
/// [`same_in_fancy_regex`] accepts. No `fancy-regex` flag is used, and every
/// class is an explicit one.
struct Emitter<'a> {
    bits: &'a [[bool; 256]],
    out: String,
}

impl Emitter<'_> {
    fn node(&mut self, node: &Node) {
        match node {
            Node::Empty => {}
            Node::Char(pred) => {
                let class = Self::class_of(pred, self.bits);
                self.out.push_str(&class);
            }
            Node::Slice(chars, fold) => {
                for &c in chars {
                    let class = Self::set_class(&slice_char(c, *fold));
                    self.out.push_str(&class);
                }
            }
            Node::Sequence(nodes) => {
                for node in nodes {
                    self.node(node);
                }
            }
            Node::Alternation(nodes) => {
                self.out.push_str("(?:");
                for (i, node) in nodes.iter().enumerate() {
                    if i > 0 {
                        self.out.push('|');
                    }
                    self.node(node);
                }
                self.out.push(')');
            }
            Node::Group(kind, body) => {
                self.out.push_str(match kind {
                    GroupKind::Capturing => "(",
                    GroupKind::Named(_) => "(?<",
                    GroupKind::NonCapturing => "(?:",
                    GroupKind::Atomic => "(?>",
                    GroupKind::LookAhead => "(?=",
                    GroupKind::NegativeLookAhead => "(?!",
                    GroupKind::LookBehind {
                        negative: false, ..
                    } => "(?<=",
                    GroupKind::LookBehind { negative: true, .. } => "(?<!",
                });
                if let GroupKind::Named(name) = kind {
                    self.out.push_str(name);
                    self.out.push('>');
                }
                self.node(body);
                self.out.push(')');
            }
            Node::Repeat {
                body,
                min,
                max,
                greed,
                ..
            } => {
                // `fancy-regex` 0.19.2 rewrites an unbounded repetition beside
                // or inside another one (`optimize_ambiguous_concat_repeats`
                // and `optimize_nested_repeats` of its `optimize.rs`) into a
                // pattern with other matches: `a+b?a+` then matches `a`, and
                // `(a+?)*` takes one iteration. `{1}` around the repetition
                // changes no match and keeps the rewrites from seeing it; the
                // automaton is built without it.
                let guarded = *greed != Greed::Possessive && *max == MAX_REPS;
                match greed {
                    Greed::Possessive => self.out.push_str("(?>"),
                    _ if guarded => self.out.push_str("(?:"),
                    _ => {}
                }
                // A repeated node is one character or one group.
                self.node(body);
                self.quantifier(*min, *max);
                match greed {
                    Greed::Greedy => {}
                    Greed::Lazy => self.out.push('?'),
                    Greed::Possessive => self.out.push(')'),
                }
                if guarded {
                    self.out.push_str("){1}");
                }
            }
            Node::Assertion(assertion) => self.assertion(*assertion),
            Node::Canonical(_) | Node::BackRef { .. } | Node::LineEnding | Node::Grapheme => {
                unreachable!("INVARIANT: `same_in_fancy_regex` refuses the node")
            }
        }
    }

    fn assertion(&mut self, assertion: Assertion) {
        let text = match assertion {
            Assertion::Begin => r"\A".to_string(),
            Assertion::End => r"\z".to_string(),
            Assertion::Caret { unix: true } => r"(?:\A|(?<=\n))(?!\z)".to_string(),
            Assertion::Caret { unix: false } => {
                r"(?:\A|(?<=[\n\x{85}\x{2028}\x{2029}])|(?<=\r)(?!\n))(?!\z)".to_string()
            }
            Assertion::Dollar {
                unix: true,
                multiline: true,
            } => r"(?=\n|\z)".to_string(),
            Assertion::Dollar {
                unix: true,
                multiline: false,
            } => r"(?=\n?\z)".to_string(),
            // Before any line terminator, or at the end; never between `\r`
            // and `\n`.
            Assertion::Dollar {
                unix: false,
                multiline: true,
            } => format!(r"(?:\z|(?={LINE_TERMINATORS}))(?!(?<=\r)\n)"),
            // At the end, or before a line terminator, `\r\n` included, that
            // ends the input; never between `\r` and `\n`.
            //
            // PERF: the look-ahead accepts what `(?=(?:\r\n|T)?\z)` accepts
            // (`T` the line terminators): the end, one terminator then the
            // end, or `\r\n` then the end. Each single character sits in an
            // atomic group, which changes nothing (one character matches at
            // most one way, so there is nothing to backtrack into) and nests
            // no deeper than that form's `(?:`, but makes the body a construct
            // `fancy-regex` compiles itself, matching the class natively.
            // That form's body went whole to a regex-automata engine, whose
            // non-ASCII class costs a UTF-8 automaton build on every compile:
            // about 19 µs of the 34 µs of `oes$` (profile of task #546,
            // round 3).
            Assertion::Dollar {
                unix: false,
                multiline: false,
            } => {
                format!(r"(?=(?>{LINE_TERMINATORS})?\z|\r(?>\n)\z)(?!(?<=\r)\n)")
            }
            Assertion::Bound { both, unicode } => self.boundary(both, unicode),
            Assertion::LastMatch | Assertion::GraphemeBound => {
                unreachable!("INVARIANT: `same_in_fancy_regex` refuses the assertion")
            }
        };
        self.out.push_str(&text);
    }

    /// `\b` (`both`) or `\B`: Java's `Bound`.
    ///
    /// A position is a boundary where exactly one of the characters around it
    /// is a word character: `\w` (Unicode's under `UNICODE_CHARACTER_CLASS`),
    /// or a non-spacing mark that ends a run of non-spacing marks after a
    /// letter or digit. Java walks back over that run one UTF-16 unit at a
    /// time and stops at a surrogate, so the base and the marks before the
    /// last one must lie in the Basic Multilingual Plane.
    fn boundary(&self, both: bool, unicode: bool) -> String {
        let word = Self::class_of(&word(unicode), self.bits);
        let base = r"[[\p{gc=L}\p{gc=Nd}]&&[\x{0}-\x{FFFF}]]";
        let mark = r"[\p{gc=Mn}&&[\x{0}-\x{FFFF}]]";
        let left = format!(r"(?<={word}|{base}{mark}+)");
        let right = format!(r"(?={word}|\p{{gc=Mn}}(?<={base}{mark}*\p{{gc=Mn}}))");
        if both {
            format!("(?:{left}(?!{right})|(?!{left}){right})")
        } else {
            format!("(?:{left}{right}|(?!{left})(?!{right}))")
        }
    }

    /// The quantifier of a repetition from `min` to `max`, greedy.
    fn quantifier(&mut self, min: u32, max: u32) {
        let _ = match (min, max) {
            (0, 1) => write!(self.out, "?"),
            (0, MAX_REPS) => write!(self.out, "*"),
            (1, MAX_REPS) => write!(self.out, "+"),
            (min, MAX_REPS) => write!(self.out, "{{{min},}}"),
            (min, max) if min == max => write!(self.out, "{{{min}}}"),
            (min, max) => write!(self.out, "{{{min},{max}}}"),
        };
    }

    /// The `regex-syntax` class, brackets included, of a predicate.
    fn class_of(pred: &Pred, bits: &[[bool; 256]]) -> String {
        match pred {
            Pred::Set(set, _) => Self::set_class(set),
            Pred::Class(text) => text.clone(),
            Pred::Bits(index) => Self::set_class(&CharSet::of_bits(&bits[*index])),
            Pred::Union(members) => {
                let mut out = String::from("[");
                for member in members {
                    out.push_str(&Self::class_of(member, bits));
                }
                out.push(']');
                out
            }
            Pred::And(left, right) => format!(
                "[{}&&{}]",
                Self::class_of(left, bits),
                Self::class_of(right, bits)
            ),
            // A difference rather than `[^…]`: `regex-syntax` complements a
            // class with members on both sides of the surrogates, in separate
            // ranges, into one that also holds U+D7FF and U+E000.
            Pred::Not(inner) => format!("[{ANY}--{}]", Self::class_of(inner, bits)),
        }
    }

    /// An explicit set. No Rust string holds a surrogate code point, so the
    /// surrogates are left out, and the ranges on either side of them are
    /// joined into one range across them: `regex-syntax` complements a class
    /// whose only gap is the surrogates into `[\x{D7FF}\x{E000}]`, where a
    /// range across them complements correctly.
    fn set_class(set: &CharSet) -> String {
        let surrogate = |c: u32| (0xD800..=0xDFFF).contains(&c);
        let mut ranges: Vec<(u32, u32)> = Vec::new();
        for &(lo, hi) in &set.ranges {
            let lo = if surrogate(lo) { 0xE000 } else { lo };
            let hi = if surrogate(hi) { 0xD7FF } else { hi };
            if lo > hi {
                continue;
            }
            match ranges.last_mut() {
                Some(last) if last.1 == 0xD7FF && lo == 0xE000 => last.1 = hi,
                _ => ranges.push((lo, hi)),
            }
        }
        if ranges.is_empty() {
            return r"[^\x{0}-\x{10FFFF}]".to_string();
        }
        let mut out = String::from("[");
        for (lo, hi) in ranges {
            let _ = if lo == hi {
                write!(out, r"\x{{{lo:X}}}")
            } else {
                write!(out, r"\x{{{lo:X}}}-\x{{{hi:X}}}")
            };
        }
        out.push(']');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_table_is_sorted() {
        let keys: Vec<u32> = tables::CASE_MAPPINGS.iter().step_by(3).copied().collect();
        assert!(keys.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(to_upper(u32::from(b'a')), u32::from(b'A'));
        assert_eq!(to_lower(0x130), u32::from(b'i'));
        assert_eq!(to_upper(0x1F80), 0x1F88);
    }

    /// What Java makes of `pattern` over `sample`, in the encoding of the
    /// `RuceneMemberContractsFixture` corpus: `OK|<code-point start>:<hex
    /// match>,…` over `Matcher.find()`, or `ERR` when `Pattern.compile`
    /// throws.
    fn outcome(pattern: &str, sample: &str) -> String {
        let Ok(pattern) = JavaPattern::compile(pattern, 0) else {
            return "ERR".to_string();
        };
        let mut matcher = pattern.matcher(&sample.encode_utf16().collect::<Vec<_>>());
        let mut found = Vec::new();
        while matcher.find() {
            let (start, end) = (matcher.match_start(), matcher.match_end());
            let hex: String = String::from_utf16_lossy(&matcher.text()[start..end])
                .bytes()
                .map(|b| format!("{b:02x}"))
                .collect();
            let start = unicode::code_points(&matcher.text()[..start]).len();
            found.push(format!("{start}:{hex}"));
        }
        format!("OK|{}", found.join(","))
    }

    /// Constructs outside the fixture's corpus whose Java meaning the parser
    /// reproduces, each pinned to what JDK 25.0.4 printed for it (oracle
    /// `RegexOracle.java` of rmp task #243, probe list `unit.py`): case folding
    /// of a lone literal, a run of literals and a class member; property names
    /// and their case-insensitive forms; the characters a class accumulates
    /// before and after `&&`; comments mode; `\Q…\E`; inline flag scope;
    /// quantifiers over quantifiers, over nothing and over zero-width nodes;
    /// `\R` under repetition; look-behind length checks; back reference
    /// numbering; anchors; boundaries; grapheme clusters.
    #[test]
    fn translation_matches_the_jdk_on_constructs_outside_the_corpus() {
        let rows: &[(&str, &str, &str)] = &[
            ("(?iu)\u{df}", "\u{1e9e}", "OK|"),
            ("(?iu)\u{df}x", "\u{1e9e}x", "OK|0:e1ba9e78"),
            ("(?iu)\u{df}x+", "\u{1e9e}x", "OK|"),
            ("(?iu)[\u{df}]", "\u{1e9e}", "OK|"),
            ("(?iu)\u{1e9e}", "\u{df}\u{1e9e}", "OK|0:c39f,1:e1ba9e"),
            ("(?iu)i", "iI\u{130}\u{131}", "OK|0:69,1:49,2:c4b0,3:c4b1"),
            ("(?i)[h-j]", "iI\u{130}\u{131}", "OK|0:69,1:49"),
            (
                "(?iu)[h-j]",
                "iI\u{130}\u{131}",
                "OK|0:69,1:49,2:c4b0,3:c4b1",
            ),
            ("(?i)\\x{212a}", "kK\u{212a}", "OK|2:e284aa"),
            ("(?iu)[k]", "kK\u{212a}", "OK|0:6b,1:4b,2:e284aa"),
            (
                "(?iu)[\u{b5}]",
                "\u{b5}\u{39c}\u{3bc}",
                "OK|0:c2b5,1:ce9c,2:cebc",
            ),
            (
                "(?i)\\p{Lu}+",
                "aZ\u{e9}\u{c9}\u{1c5}",
                "OK|0:615ac3a9c389c785",
            ),
            ("(?i)\\p{Lower}+", "aZ\u{e9}\u{c9}", "OK|0:615a"),
            ("(?U)\\p{lower}", "a", "OK|0:61"),
            ("\\p{IsLower}+", "ab\u{e9}", "OK|0:6162c3a9"),
            ("\\p{Latin}", "a", "ERR"),
            ("\\p{InGreek_and_Coptic}", "a", "ERR"),
            ("\\p{InBasic_Latin}+", "a\u{e9}", "OK|0:61"),
            ("[a&&&b]", "ab&", "OK|0:61,1:62,2:26"),
            ("[ab&&[b]c]", "abc", "OK|1:62"),
            ("[a&&]", "a", "OK|0:61"),
            ("[&&]", "&a", "ERR"),
            ("[[x]a&&]", "x", "ERR"),
            ("[a&&&&b]", "ab", "OK|"),
            ("[\\d-a]", "a-1", "OK|0:61,1:2d,2:31"),
            ("[a-\\d]", "a", "ERR"),
            ("[^]a]", "]ab", "OK|2:62"),
            ("(?x)[a#]\u{a}b]", "a]b", "OK|0:61,2:62"),
            ("(?x)\\p{ L}", "a", "OK|0:61"),
            ("(?x)\\p{ IsL }", "a", "ERR"),
            ("(?x)a{ 2}", "aa", "ERR"),
            ("(?x)a #c\u{2028}b", "ab", "OK|"),
            ("(?x)a #c\u{d}b", "ab", "OK|0:6162"),
            ("(?x)[ ^a]", "a^b", "OK|0:61,1:5e"),
            ("(?x)( ? : a)", "a", "OK|0:61"),
            ("\\x\\Q41\\E", "A", "ERR"),
            ("\\c\\Qa\\E", "!\u{1}", "OK|0:21"),
            ("\\Q\\\\E", "a\\b", "OK|1:5c"),
            ("\\E", "E", "ERR"),
            ("[a\\Q-\\Ec]", "a-bc", "OK|0:61,1:2d,3:63"),
            ("(a(?i)b)c", "aBc aBC", "OK|0:614263"),
            ("(?U-u)(?i)\u{e9}", "\u{c9}", "OK|"),
            ("(?U)(?-u)\\w", "\u{e9}", "OK|0:c3a9"),
            ("a**", "aa", "ERR"),
            ("a*{2}", "aa", "OK|0:6161,2:"),
            ("{2}", "a", "OK|0:,1:"),
            ("x{2}{3}", "xxxxxx", "OK|0:7878,2:7878,4:7878"),
            ("a+{0}b", "aab", "OK|0:616162"),
            ("a?{1,3}+b", "ab", "OK|0:6162"),
            ("(a*{2})b\\1", "aabaa", "OK|0:6161626161"),
            ("(?i)a*{2}?B", "AAb", "OK|0:414162"),
            ("a|{3}", "ba", "OK|0:,1:61,2:"),
            ("(?<=a{1}{2})b", "ab", "OK|1:62"),
            ("\\d{1}{2,}", "12", "OK|0:31,1:32"),
            ("(?=a)*b", "ab", "OK|1:62"),
            ("(?=a)+b", "ab", "OK|"),
            ("()*\\1", "a", "OK|"),
            ("()??\\1", "a", "OK|0:,1:"),
            ("()*+\\1", "a", "OK|0:,1:"),
            ("(?:(?=(a)))*\\1", "a", "OK|0:61"),
            ("\\R\\n", "\u{d}\u{a}", "OK|0:0d0a"),
            ("\\R{2}", "\u{d}\u{a}", "OK|"),
            ("(?:\\R){2}", "\u{d}\u{a}", "OK|"),
            ("(?:\\R)?\\n", "\u{d}\u{a}", "OK|0:0d0a"),
            ("(?<=(?:ab)*)c", "abc", "ERR"),
            ("(?<=(a)*)d", "aad", "OK|2:64"),
            ("(a)(?<=\\1)b", "ab", "ERR"),
            ("(?<=(a|bc)?)d", "abcd", "OK|3:64"),
            ("(a)\\10", "aa0", "OK|0:616130"),
            (
                "(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)\\10",
                "abcdefghijj",
                "OK|0:6162636465666768696a6a",
            ),
            ("(a)\\2", "aa", "OK|"),
            ("(?<n>a)(?<n>b)", "ab", "ERR"),
            ("\\k<n>(?<n>a)", "aa", "ERR"),
            ("$", "a\u{d}\u{a}", "OK|1:,3:"),
            ("(?m)^", "a\u{a}", "OK|0:"),
            ("(?md)$", "a\u{d}\u{a}b\u{a}", "OK|2:,4:,5:"),
            ("\\b", "a\u{301}b \u{e9}", "OK|0:,3:"),
            ("\\b", "\u{e9}\u{301} ", "OK|1:,2:"),
            ("\\X", "\u{915}\u{94d}\u{937}", "OK|0:e0a495e0a58de0a4b7"),
            (
                "\\X",
                "\u{1f1fa}\u{1f1f8}\u{1f1eb}",
                "OK|0:f09f87baf09f87b8,2:f09f87ab",
            ),
            ("\\b{g}", "\u{1f1fa}\u{1f1f8}\u{1f1eb}", "OK|0:,2:,3:"),
            ("\\b{g}", "e\u{301}x", "OK|0:,2:,3:"),
            ("a\\X", "a\u{308}b", "OK|0:61cc88"),
        ];
        for &(pattern, sample, java) in rows {
            assert_eq!(
                outcome(pattern, sample),
                java,
                "{pattern:?} over {sample:?}"
            );
        }
    }

    /// `\N{name}` resolves its name as `Character.codePointOf` does: a name
    /// `Character.getName` gives, upper-cased and without the characters up
    /// to U+0020 around it, or the algorithmic name of an assigned code point
    /// without one. Each row is pinned to what JDK 25.0.4 printed for it
    /// (oracle `RegexOracle.java` of rmp task #243, probe list
    /// `unit_names.py`); the oracle's exhaustive run over every named code
    /// point is the differential `n1.py`. An unknown name fails as Java's
    /// `Pattern` does, with `Unknown character name [<name>]` near the closing
    /// brace (`\N{NOPE}`: index 7).
    #[test]
    fn named_characters_resolve_as_character_code_point_of() {
        let rows: &[(&str, &str, &str)] = &[
            ("\\N{LATIN SMALL LETTER A}", "a", "OK|0:61"),
            ("\\N{latin small letter a}", "a", "OK|0:61"),
            ("\\N{ \u{9}LINE FEED (LF) }", "a\u{a}b", "OK|1:0a"),
            ("\\N{LINE FEED}", "\u{a}", "ERR"),
            ("\\N{ZERO WIDTH NO-BREAK SPACE}", "\u{feff}", "OK|0:efbbbf"),
            ("\\N{BYTE ORDER MARK}", "\u{feff}", "ERR"),
            ("\\N{lat\u{131}n small letter a}", "a", "OK|0:61"),
            ("\\N{\u{17f}pace}", " ", "OK|0:20"),
            ("\\N{\u{2003}LATIN SMALL LETTER A}", "a", "ERR"),
            ("\\N{LATIN  SMALL LETTER A}", "a", "ERR"),
            (
                "\\N{DESERET CAPITAL LETTER LONG I}",
                "\u{10400}",
                "OK|0:f0909080",
            ),
            (
                "\\N{CJK UNIFIED IDEOGRAPHS 4E00}",
                "\u{4e00}",
                "OK|0:e4b880",
            ),
            (
                "\\N{cjk unified ideographs 9fff}",
                "\u{9fff}",
                "OK|0:e9bfbf",
            ),
            ("\\N{CJK UNIFIED IDEOGRAPHS 04E00}", "\u{4e00}", "ERR"),
            ("\\N{CJK UNIFIED IDEOGRAPHS +4E00}", "\u{4e00}", "ERR"),
            ("\\N{HANGUL SYLLABLES AC00}", "\u{ac00}", "OK|0:eab080"),
            ("\\N{HANGUL SYLLABLE GA}", "\u{ac00}", "ERR"),
            ("\\N{LATIN 1 SUPPLEMENT 84}", "\u{84}", "OK|0:c284"),
            ("\\N{LATIN-1 SUPPLEMENT 84}", "\u{84}", "ERR"),
            ("\\N{BASIC LATIN 41}", "A", "ERR"),
            ("\\N{TANGUT SUPPLEMENT 18D00}", "\u{18d00}", "OK|0:f098b480"),
            (
                "\\N{SUPPLEMENTARY PRIVATE USE AREA B 10FFFD}",
                "\u{10fffd}",
                "OK|0:f48fbfbd",
            ),
            ("\\N{HIGH SURROGATES D800}", "a", "OK|"),
            ("\\N{NOPE}", "a", "ERR"),
            (
                "[\\N{LATIN SMALL LETTER A}-\\N{LATIN SMALL LETTER C}]+",
                "abcd",
                "OK|0:616263",
            ),
            ("(?x)\\N {LATIN SMALL LETTER A}", "a", "OK|0:61"),
            ("\\N{LATIN SMALL LETTER A", "a", "ERR"),
            ("\\N", "a", "ERR"),
            ("\\N{}", "a", "ERR"),
        ];
        for &(pattern, sample, java) in rows {
            assert_eq!(
                outcome(pattern, sample),
                java,
                "{pattern:?} over {sample:?}"
            );
        }
        let error = JavaPattern::compile(r"\N{NOPE}", 0).expect_err("an unknown name");
        assert_eq!(
            (error.description.as_str(), error.index),
            ("Unknown character name [NOPE]", 7)
        );
    }

    /// Every `find()` of a matcher, with each group's bounds, until it fails.
    fn finds(pattern: &JavaPattern, input: &[u16]) -> Vec<Vec<i32>> {
        let mut matcher = pattern.matcher(input);
        let mut found = Vec::new();
        while matcher.find() {
            found.push(
                (0..=matcher.group_count() as i32)
                    .flat_map(|g| {
                        [
                            matcher.start_group(g).expect("a match"),
                            matcher.end_group(g).expect("a match"),
                        ]
                    })
                    .collect(),
            );
        }
        found
    }

    /// `$` and `\Z` outside `MULTILINE` and `UNIX_LINES` mode (Java's
    /// `Dollar`), each row pinned to what JDK 25.0.5 printed for it (oracle
    /// `DollarOracle.java` of rmp task #546, round 3): the end of the input,
    /// before a final line terminator of each kind (`\r\n` as one), never
    /// between `\r` and `\n`, never before a terminator that does not end
    /// the input, and never before `\u{b}` or `\u{c}`. The matcher, with its
    /// pre-check, finds the same matches.
    #[test]
    fn dollar_matches_the_jdk() {
        let rows: &[(&str, &str, &str)] = &[
            ("$", "", "OK|0:"),
            ("$", "a", "OK|1:"),
            ("$", "oes", "OK|3:"),
            ("$", "a\u{a}", "OK|1:,2:"),
            ("$", "a\u{d}", "OK|1:,2:"),
            ("$", "a\u{d}\u{a}", "OK|1:,3:"),
            ("$", "a\u{85}", "OK|1:,2:"),
            ("$", "a\u{2028}", "OK|1:,2:"),
            ("$", "a\u{2029}", "OK|1:,2:"),
            ("$", "a\u{a}\u{a}", "OK|2:,3:"),
            ("$", "a\u{d}\u{d}", "OK|2:,3:"),
            ("$", "a\u{a}\u{d}", "OK|2:,3:"),
            ("$", "\u{d}\u{a}", "OK|0:,2:"),
            ("$", "\u{a}", "OK|0:,1:"),
            ("$", "\u{d}", "OK|0:,1:"),
            ("$", "a\u{b}", "OK|2:"),
            ("$", "a\u{c}", "OK|2:"),
            ("$", "oes\u{d}\u{a}", "OK|3:,5:"),
            ("$", "oes\u{2029}", "OK|3:,4:"),
            ("$", "contratacoes", "OK|12:"),
            ("$", "a\u{a}b", "OK|3:"),
            ("$", "b\u{d}\u{a}a\u{d}\u{a}", "OK|4:,6:"),
            ("$", "ab\u{2028}", "OK|2:,3:"),
            ("$", "x\u{85}", "OK|1:,2:"),
            ("$", "y", "OK|1:"),
            ("$", "a\u{d}\u{a}b", "OK|4:"),
            ("a$", "", "OK|"),
            ("a$", "a", "OK|0:61"),
            ("a$", "oes", "OK|"),
            ("a$", "a\u{a}", "OK|0:61"),
            ("a$", "a\u{d}", "OK|0:61"),
            ("a$", "a\u{d}\u{a}", "OK|0:61"),
            ("a$", "a\u{85}", "OK|0:61"),
            ("a$", "a\u{2028}", "OK|0:61"),
            ("a$", "a\u{2029}", "OK|0:61"),
            ("a$", "a\u{a}\u{a}", "OK|"),
            ("a$", "a\u{d}\u{d}", "OK|"),
            ("a$", "a\u{a}\u{d}", "OK|"),
            ("a$", "\u{d}\u{a}", "OK|"),
            ("a$", "\u{a}", "OK|"),
            ("a$", "\u{d}", "OK|"),
            ("a$", "a\u{b}", "OK|"),
            ("a$", "a\u{c}", "OK|"),
            ("a$", "oes\u{d}\u{a}", "OK|"),
            ("a$", "oes\u{2029}", "OK|"),
            ("a$", "contratacoes", "OK|"),
            ("a$", "a\u{a}b", "OK|"),
            ("a$", "b\u{d}\u{a}a\u{d}\u{a}", "OK|3:61"),
            ("a$", "ab\u{2028}", "OK|"),
            ("a$", "x\u{85}", "OK|"),
            ("a$", "y", "OK|"),
            ("a$", "a\u{d}\u{a}b", "OK|"),
            ("oes$", "", "OK|"),
            ("oes$", "a", "OK|"),
            ("oes$", "oes", "OK|0:6f6573"),
            ("oes$", "a\u{a}", "OK|"),
            ("oes$", "a\u{d}", "OK|"),
            ("oes$", "a\u{d}\u{a}", "OK|"),
            ("oes$", "a\u{85}", "OK|"),
            ("oes$", "a\u{2028}", "OK|"),
            ("oes$", "a\u{2029}", "OK|"),
            ("oes$", "a\u{a}\u{a}", "OK|"),
            ("oes$", "a\u{d}\u{d}", "OK|"),
            ("oes$", "a\u{a}\u{d}", "OK|"),
            ("oes$", "\u{d}\u{a}", "OK|"),
            ("oes$", "\u{a}", "OK|"),
            ("oes$", "\u{d}", "OK|"),
            ("oes$", "a\u{b}", "OK|"),
            ("oes$", "a\u{c}", "OK|"),
            ("oes$", "oes\u{d}\u{a}", "OK|0:6f6573"),
            ("oes$", "oes\u{2029}", "OK|0:6f6573"),
            ("oes$", "contratacoes", "OK|9:6f6573"),
            ("oes$", "a\u{a}b", "OK|"),
            ("oes$", "b\u{d}\u{a}a\u{d}\u{a}", "OK|"),
            ("oes$", "ab\u{2028}", "OK|"),
            ("oes$", "x\u{85}", "OK|"),
            ("oes$", "y", "OK|"),
            ("oes$", "a\u{d}\u{a}b", "OK|"),
            ("\u{5c}Z", "", "OK|0:"),
            ("\u{5c}Z", "a", "OK|1:"),
            ("\u{5c}Z", "oes", "OK|3:"),
            ("\u{5c}Z", "a\u{a}", "OK|1:,2:"),
            ("\u{5c}Z", "a\u{d}", "OK|1:,2:"),
            ("\u{5c}Z", "a\u{d}\u{a}", "OK|1:,3:"),
            ("\u{5c}Z", "a\u{85}", "OK|1:,2:"),
            ("\u{5c}Z", "a\u{2028}", "OK|1:,2:"),
            ("\u{5c}Z", "a\u{2029}", "OK|1:,2:"),
            ("\u{5c}Z", "a\u{a}\u{a}", "OK|2:,3:"),
            ("\u{5c}Z", "a\u{d}\u{d}", "OK|2:,3:"),
            ("\u{5c}Z", "a\u{a}\u{d}", "OK|2:,3:"),
            ("\u{5c}Z", "\u{d}\u{a}", "OK|0:,2:"),
            ("\u{5c}Z", "\u{a}", "OK|0:,1:"),
            ("\u{5c}Z", "\u{d}", "OK|0:,1:"),
            ("\u{5c}Z", "a\u{b}", "OK|2:"),
            ("\u{5c}Z", "a\u{c}", "OK|2:"),
            ("\u{5c}Z", "oes\u{d}\u{a}", "OK|3:,5:"),
            ("\u{5c}Z", "oes\u{2029}", "OK|3:,4:"),
            ("\u{5c}Z", "contratacoes", "OK|12:"),
            ("\u{5c}Z", "a\u{a}b", "OK|3:"),
            ("\u{5c}Z", "b\u{d}\u{a}a\u{d}\u{a}", "OK|4:,6:"),
            ("\u{5c}Z", "ab\u{2028}", "OK|2:,3:"),
            ("\u{5c}Z", "x\u{85}", "OK|1:,2:"),
            ("\u{5c}Z", "y", "OK|1:"),
            ("\u{5c}Z", "a\u{d}\u{a}b", "OK|4:"),
            ("a\u{5c}Z", "", "OK|"),
            ("a\u{5c}Z", "a", "OK|0:61"),
            ("a\u{5c}Z", "oes", "OK|"),
            ("a\u{5c}Z", "a\u{a}", "OK|0:61"),
            ("a\u{5c}Z", "a\u{d}", "OK|0:61"),
            ("a\u{5c}Z", "a\u{d}\u{a}", "OK|0:61"),
            ("a\u{5c}Z", "a\u{85}", "OK|0:61"),
            ("a\u{5c}Z", "a\u{2028}", "OK|0:61"),
            ("a\u{5c}Z", "a\u{2029}", "OK|0:61"),
            ("a\u{5c}Z", "a\u{a}\u{a}", "OK|"),
            ("a\u{5c}Z", "a\u{d}\u{d}", "OK|"),
            ("a\u{5c}Z", "a\u{a}\u{d}", "OK|"),
            ("a\u{5c}Z", "\u{d}\u{a}", "OK|"),
            ("a\u{5c}Z", "\u{a}", "OK|"),
            ("a\u{5c}Z", "\u{d}", "OK|"),
            ("a\u{5c}Z", "a\u{b}", "OK|"),
            ("a\u{5c}Z", "a\u{c}", "OK|"),
            ("a\u{5c}Z", "oes\u{d}\u{a}", "OK|"),
            ("a\u{5c}Z", "oes\u{2029}", "OK|"),
            ("a\u{5c}Z", "contratacoes", "OK|"),
            ("a\u{5c}Z", "a\u{a}b", "OK|"),
            ("a\u{5c}Z", "b\u{d}\u{a}a\u{d}\u{a}", "OK|3:61"),
            ("a\u{5c}Z", "ab\u{2028}", "OK|"),
            ("a\u{5c}Z", "x\u{85}", "OK|"),
            ("a\u{5c}Z", "y", "OK|"),
            ("a\u{5c}Z", "a\u{d}\u{a}b", "OK|"),
            ("(?:a|b)$", "", "OK|"),
            ("(?:a|b)$", "a", "OK|0:61"),
            ("(?:a|b)$", "oes", "OK|"),
            ("(?:a|b)$", "a\u{a}", "OK|0:61"),
            ("(?:a|b)$", "a\u{d}", "OK|0:61"),
            ("(?:a|b)$", "a\u{d}\u{a}", "OK|0:61"),
            ("(?:a|b)$", "a\u{85}", "OK|0:61"),
            ("(?:a|b)$", "a\u{2028}", "OK|0:61"),
            ("(?:a|b)$", "a\u{2029}", "OK|0:61"),
            ("(?:a|b)$", "a\u{a}\u{a}", "OK|"),
            ("(?:a|b)$", "a\u{d}\u{d}", "OK|"),
            ("(?:a|b)$", "a\u{a}\u{d}", "OK|"),
            ("(?:a|b)$", "\u{d}\u{a}", "OK|"),
            ("(?:a|b)$", "\u{a}", "OK|"),
            ("(?:a|b)$", "\u{d}", "OK|"),
            ("(?:a|b)$", "a\u{b}", "OK|"),
            ("(?:a|b)$", "a\u{c}", "OK|"),
            ("(?:a|b)$", "oes\u{d}\u{a}", "OK|"),
            ("(?:a|b)$", "oes\u{2029}", "OK|"),
            ("(?:a|b)$", "contratacoes", "OK|"),
            ("(?:a|b)$", "a\u{a}b", "OK|2:62"),
            ("(?:a|b)$", "b\u{d}\u{a}a\u{d}\u{a}", "OK|3:61"),
            ("(?:a|b)$", "ab\u{2028}", "OK|1:62"),
            ("(?:a|b)$", "x\u{85}", "OK|"),
            ("(?:a|b)$", "y", "OK|"),
            ("(?:a|b)$", "a\u{d}\u{a}b", "OK|3:62"),
            ("$\u{5c}n", "", "OK|"),
            ("$\u{5c}n", "a", "OK|"),
            ("$\u{5c}n", "oes", "OK|"),
            ("$\u{5c}n", "a\u{a}", "OK|1:0a"),
            ("$\u{5c}n", "a\u{d}", "OK|"),
            ("$\u{5c}n", "a\u{d}\u{a}", "OK|"),
            ("$\u{5c}n", "a\u{85}", "OK|"),
            ("$\u{5c}n", "a\u{2028}", "OK|"),
            ("$\u{5c}n", "a\u{2029}", "OK|"),
            ("$\u{5c}n", "a\u{a}\u{a}", "OK|2:0a"),
            ("$\u{5c}n", "a\u{d}\u{d}", "OK|"),
            ("$\u{5c}n", "a\u{a}\u{d}", "OK|"),
            ("$\u{5c}n", "\u{d}\u{a}", "OK|"),
            ("$\u{5c}n", "\u{a}", "OK|0:0a"),
            ("$\u{5c}n", "\u{d}", "OK|"),
            ("$\u{5c}n", "a\u{b}", "OK|"),
            ("$\u{5c}n", "a\u{c}", "OK|"),
            ("$\u{5c}n", "oes\u{d}\u{a}", "OK|"),
            ("$\u{5c}n", "oes\u{2029}", "OK|"),
            ("$\u{5c}n", "contratacoes", "OK|"),
            ("$\u{5c}n", "a\u{a}b", "OK|"),
            ("$\u{5c}n", "b\u{d}\u{a}a\u{d}\u{a}", "OK|"),
            ("$\u{5c}n", "ab\u{2028}", "OK|"),
            ("$\u{5c}n", "x\u{85}", "OK|"),
            ("$\u{5c}n", "y", "OK|"),
            ("$\u{5c}n", "a\u{d}\u{a}b", "OK|"),
            ("a$\u{5c}r\u{5c}n", "", "OK|"),
            ("a$\u{5c}r\u{5c}n", "a", "OK|"),
            ("a$\u{5c}r\u{5c}n", "oes", "OK|"),
            ("a$\u{5c}r\u{5c}n", "a\u{a}", "OK|"),
            ("a$\u{5c}r\u{5c}n", "a\u{d}", "OK|"),
            ("a$\u{5c}r\u{5c}n", "a\u{d}\u{a}", "OK|0:610d0a"),
            ("a$\u{5c}r\u{5c}n", "a\u{85}", "OK|"),
            ("a$\u{5c}r\u{5c}n", "a\u{2028}", "OK|"),
            ("a$\u{5c}r\u{5c}n", "a\u{2029}", "OK|"),
            ("a$\u{5c}r\u{5c}n", "a\u{a}\u{a}", "OK|"),
            ("a$\u{5c}r\u{5c}n", "a\u{d}\u{d}", "OK|"),
            ("a$\u{5c}r\u{5c}n", "a\u{a}\u{d}", "OK|"),
            ("a$\u{5c}r\u{5c}n", "\u{d}\u{a}", "OK|"),
            ("a$\u{5c}r\u{5c}n", "\u{a}", "OK|"),
            ("a$\u{5c}r\u{5c}n", "\u{d}", "OK|"),
            ("a$\u{5c}r\u{5c}n", "a\u{b}", "OK|"),
            ("a$\u{5c}r\u{5c}n", "a\u{c}", "OK|"),
            ("a$\u{5c}r\u{5c}n", "oes\u{d}\u{a}", "OK|"),
            ("a$\u{5c}r\u{5c}n", "oes\u{2029}", "OK|"),
            ("a$\u{5c}r\u{5c}n", "contratacoes", "OK|"),
            ("a$\u{5c}r\u{5c}n", "a\u{a}b", "OK|"),
            ("a$\u{5c}r\u{5c}n", "b\u{d}\u{a}a\u{d}\u{a}", "OK|3:610d0a"),
            ("a$\u{5c}r\u{5c}n", "ab\u{2028}", "OK|"),
            ("a$\u{5c}r\u{5c}n", "x\u{85}", "OK|"),
            ("a$\u{5c}r\u{5c}n", "y", "OK|"),
            ("a$\u{5c}r\u{5c}n", "a\u{d}\u{a}b", "OK|"),
            ("x$|y", "", "OK|"),
            ("x$|y", "a", "OK|"),
            ("x$|y", "oes", "OK|"),
            ("x$|y", "a\u{a}", "OK|"),
            ("x$|y", "a\u{d}", "OK|"),
            ("x$|y", "a\u{d}\u{a}", "OK|"),
            ("x$|y", "a\u{85}", "OK|"),
            ("x$|y", "a\u{2028}", "OK|"),
            ("x$|y", "a\u{2029}", "OK|"),
            ("x$|y", "a\u{a}\u{a}", "OK|"),
            ("x$|y", "a\u{d}\u{d}", "OK|"),
            ("x$|y", "a\u{a}\u{d}", "OK|"),
            ("x$|y", "\u{d}\u{a}", "OK|"),
            ("x$|y", "\u{a}", "OK|"),
            ("x$|y", "\u{d}", "OK|"),
            ("x$|y", "a\u{b}", "OK|"),
            ("x$|y", "a\u{c}", "OK|"),
            ("x$|y", "oes\u{d}\u{a}", "OK|"),
            ("x$|y", "oes\u{2029}", "OK|"),
            ("x$|y", "contratacoes", "OK|"),
            ("x$|y", "a\u{a}b", "OK|"),
            ("x$|y", "b\u{d}\u{a}a\u{d}\u{a}", "OK|"),
            ("x$|y", "ab\u{2028}", "OK|"),
            ("x$|y", "x\u{85}", "OK|0:78"),
            ("x$|y", "y", "OK|0:79"),
            ("x$|y", "a\u{d}\u{a}b", "OK|"),
        ];
        for &(pattern, sample, java) in rows {
            assert_eq!(
                outcome(pattern, sample),
                java,
                "{pattern:?} over {sample:?}"
            );
            // The matcher (with its pre-check) finds the same starts.
            let units: Vec<u16> = sample.encode_utf16().collect();
            let pattern = JavaPattern::compile(pattern, 0).expect("the pattern compiles");
            let mut matcher = pattern.matcher(&units);
            let mut starts = Vec::new();
            while matcher.find() {
                starts.push(matcher.start().expect("a match"));
            }
            let java_starts: Vec<i32> = java["OK|".len()..]
                .split(',')
                .filter(|m| !m.is_empty())
                .map(|m| {
                    m.split(':')
                        .next()
                        .expect("a start")
                        .parse()
                        .expect("a number")
                })
                .collect();
            assert_eq!(
                starts,
                java_starts,
                "matcher: {:?} over {sample:?}",
                pattern.pattern()
            );
        }
    }

    /// The pre-check changes no `find()`: over anchors, boundaries,
    /// look-arounds, atomic groups, possessive and counted repetitions, line
    /// terminators, supplementary characters and unpaired surrogates, a
    /// matcher finds exactly what the units engine alone finds, whether
    /// `fancy-regex` and its pre-check run or not. It is derived for the CLI's `oes$`-style patterns and
    /// rejects inputs there (so the comparison is not vacuous), and is not
    /// derived for a back reference.
    #[test]
    fn precheck_changes_no_find() {
        let patterns = [
            "oes$",
            "aes$",
            "ois$",
            "^a",
            "(?m)^a$",
            "a$",
            "\\bfoo\\b",
            "\\Bo",
            "(?<=a)b",
            "a(?=b)",
            "(?!a)b",
            "(?<!x)y+",
            "(?>a|ab)c",
            "a*+b",
            "a{2,3}?",
            "\\Ga",
            "\\R",
            "x\\z",
            "x\\Z",
            "[a-c&&b]+",
            "(?i)oes$",
            "(?u)(?i)\u{e7}\u{f5}es$",
            "\u{1F600}$",
            "(a)|b",
            "(?<n>o)(e)s$",
            "(a)\\1",
            "a.c",
            "",
            "x*",
        ];
        let samples: Vec<Vec<u16>> = [
            "",
            "a",
            "b",
            "ab",
            "aab",
            "abc",
            "oes",
            "contratacoes",
            "OES",
            "oesx",
            "oes\n",
            "oes\r\n",
            "oes\r",
            "oes\n\n",
            "oes\u{85}",
            "foo bar foo",
            "xfoo",
            "aaab",
            "abab",
            "aaaa",
            "x\u{1F600}",
            "\u{1F600}oes",
            "\u{e7}\u{f5}es",
            "y\r\ny",
            "xy",
            "xxy",
            "a\nb\r\na",
        ]
        .iter()
        .map(|s| s.encode_utf16().collect())
        .chain([
            vec![0xD800, 0x61],
            vec![0x6F, 0x65, 0x73, 0xDC00],
            vec![0xDBFF],
        ])
        .collect();
        let mut rejected = 0;
        for regex in patterns {
            let pattern = JavaPattern::compile(regex, 0).expect("the pattern compiles");
            let mut engine_only = pattern.clone();
            engine_only.fast = None;
            for sample in &samples {
                assert_eq!(
                    finds(&pattern, sample),
                    finds(&engine_only, sample),
                    "{regex:?} over {sample:?}"
                );
                let haystack = String::from_utf16_lossy(sample);
                if pattern
                    .fast
                    .as_ref()
                    .is_some_and(|fast| !fast.may_match_from(&haystack, 0))
                {
                    rejected += 1;
                }
            }
        }
        for regex in ["oes$", "aes$", "ois$"] {
            let pattern = JavaPattern::compile(regex, 0).expect("the pattern compiles");
            let fast = pattern.fast.expect("a translation");
            assert!(fast.precheck().is_some(), "{regex:?} has a pre-check");
            assert!(!fast.may_match_from("contratacao", 0));
        }
        for regex in ["(a)\\1", "(?i)(a)\\1"] {
            let pattern = JavaPattern::compile(regex, 0).expect("the pattern compiles");
            assert!(pattern.fast.is_none(), "{regex:?} has no translation");
        }
        assert!(rejected > 0, "the pre-check rejected no input");
    }

    /// A literal pre-check answers as the automaton it replaces: over every
    /// sample and every character boundary of it, the substring search
    /// agrees with the plain automaton built from the same pre-check
    /// pattern. The CLI's patterns, an escaped metacharacter and accented
    /// letters give a literal; a class of two code points, a
    /// case-insensitive leaf and a repetition do not.
    #[test]
    fn literal_precheck_answers_as_the_automaton() {
        let literal_patterns = [
            ("oes$", "oes"),
            ("aes$", "aes"),
            ("ois$", "ois"),
            ("^abc", "abc"),
            ("a\\.b$", "a.b"),
            ("\u{e7}\u{f5}es$", "\u{e7}\u{f5}es"),
            ("x\\z", "x"),
            ("(a)(?=b)c", "ac"),
            ("\\bfoo\\b", "foo"),
        ];
        let samples = [
            "",
            "a",
            "oes",
            "contratacoes",
            "OES",
            "oes\r\n",
            "xoesx",
            "a.b",
            "axb",
            "abc",
            "zabc",
            "ac",
            "foo bar",
            "\u{e7}\u{f5}es",
            "\u{1F600}oes\u{e7}",
            "x\u{85}",
        ];
        for (regex, expected) in literal_patterns {
            let pattern = JavaPattern::compile(regex, 0).expect("the pattern compiles");
            let pattern = pattern.fast.expect("a translation");
            match pattern.precheck() {
                Some(Precheck::Literal(literal)) => assert_eq!(literal, expected, "{regex:?}"),
                other => panic!("{regex:?} has no literal pre-check: {other:?}"),
            }
            let tree = fancy_regex::Expr::parse_tree(pattern.find_regex().as_str())
                .expect("the translation parses");
            let superset = superset_expr(&tree.expr).expect("a pre-check exists");
            let mut rendered = String::new();
            superset.to_str(&mut rendered, 0);
            let automaton = fancy_regex::Regex::new(&rendered).expect("the pre-check compiles");
            for sample in samples {
                for pos in (0..=sample.len()).filter(|&pos| sample.is_char_boundary(pos)) {
                    assert_eq!(
                        pattern.may_match_from(sample, pos),
                        automaton
                            .is_match_input(fancy_regex::RegexInput::new(sample).from_pos(pos))
                            .expect("a plain automaton"),
                        "{regex:?} over {sample:?} from {pos}"
                    );
                }
            }
        }
        for regex in ["[ab]c$", "(?i)oes$", "a+$"] {
            let pattern = JavaPattern::compile(regex, 0).expect("the pattern compiles");
            let pattern = pattern.fast.expect("a translation");
            assert!(
                !matches!(pattern.precheck(), Some(Precheck::Literal(_))),
                "{regex:?} has a literal pre-check"
            );
        }
        assert_eq!(one_code_point_class("[o]"), Some('o'));
        assert_eq!(one_code_point_class("[\\.]"), Some('.'));
        assert_eq!(one_code_point_class("[^o]"), None);
        assert_eq!(one_code_point_class("[a-c]"), None);
        assert_eq!(one_code_point_class("[\\d]"), None);
        assert_eq!(one_code_point_class("[ ]"), None);
    }

    /// `contains_literal` answers as `str::contains` on both sides of its
    /// short-haystack threshold: every needle (empty, one byte, the CLI's
    /// literals, multi-byte, repeated bytes) over every suffix, from each
    /// character boundary, of haystacks shorter and longer than 16 bytes plus
    /// the needle.
    #[test]
    fn contains_literal_answers_as_str_contains() {
        let needles = [
            "",
            "o",
            "oes",
            "aes",
            "ois",
            "a.b",
            "aaa",
            "ab",
            "\u{e7}\u{f5}es",
            "\u{1F600}",
        ];
        let haystacks = [
            "",
            "a",
            "oes",
            "OES",
            "xoesx",
            "contratacoes",
            "aaaaab",
            "abababab",
            "a.b",
            "axb",
            "\u{e7}\u{f5}es",
            "\u{1F600}oes\u{e7}",
            "xxxxxxxxxxxxxxxxxxoe",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaab",
            "administracao central do sistema de saude oes",
            "\u{e7}\u{e7}\u{e7}\u{e7}\u{e7}\u{e7}\u{e7}\u{e7}\u{e7}\u{e7}\u{f5}es",
        ];
        let (mut short, mut long) = (0, 0);
        for needle in needles {
            for haystack in haystacks {
                for start in (0..=haystack.len()).filter(|&i| haystack.is_char_boundary(i)) {
                    let rest = &haystack[start..];
                    if rest.len() >= 16 + needle.len() {
                        long += 1;
                    } else {
                        short += 1;
                    }
                    assert_eq!(
                        contains_literal(rest, needle),
                        rest.contains(needle),
                        "{needle:?} in {rest:?}"
                    );
                }
            }
        }
        assert!(short > 0 && long > 0, "both paths ran: {short} / {long}");
    }

    /// The anchored pattern is built on the first `matches()`, shared by the
    /// pattern's clones, and answers as `Matcher.matches()`.
    #[test]
    fn anchored_pattern_is_built_on_first_matches() {
        let pattern = JavaPattern::compile("a|ab", 0).expect("the pattern compiles");
        let whole = |pattern: &JavaPattern| {
            let fast = pattern.fast.as_ref().expect("a translation");
            fast.whole.get().is_some()
        };
        assert!(!whole(&pattern));
        let clone = pattern.clone();
        assert!(pattern.matches("ab"));
        assert!(!pattern.matches("abc"));
        assert!(whole(&clone), "the clone shares the build");
        let mut matcher = clone.matcher(&"ab".encode_utf16().collect::<Vec<_>>());
        assert!(matcher.matches());
        assert_eq!((matcher.start().unwrap(), matcher.end().unwrap()), (0, 2));
    }

    #[test]
    fn char_set_merges_ranges() {
        let mut set = CharSet::default();
        set.add_range(5, 7);
        set.add_range(1, 2);
        set.add(3);
        set.add_range(9, 12);
        set.add(8);
        assert_eq!(set.ranges, vec![(1, 3), (5, 12)]);
    }
}
