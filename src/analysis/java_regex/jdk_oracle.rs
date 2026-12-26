//! Differential test of this module against `java.util.regex`: JDK 25 runs
//! `tests/fixtures/java-regex/JavaRegexOracle.java` over the same patterns and
//! inputs, and every answer of the public route (which takes `fancy-regex`
//! where the pattern has a translation and the input no surrogate) and of the
//! units engine alone must be Java's: the exception and its message, every
//! match and its groups, the matcher's state after a failure, `split` and
//! `replaceAll`.
//!
//! The cases are fixed ones, each a construct whose answer once differed, and
//! random ones, bounded in number, in length and, in the oracle, in the
//! characters read. `RUCENE_REGEX_SEED` runs other random cases.

use std::fmt::Write as _;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::process::Command;

use super::{JavaMatcher, JavaPattern, CANON_EQ, COMMENTS, DOTALL};

use crate::census_gap_tests::jvm_fixture;

/// `JavaRegexOracle.MAX_FINDS`.
const MAX_FINDS: usize = 40;

/// The patterns of one random test, each with [`INPUTS`] inputs.
const PATTERNS: usize = 5_000;
const INPUTS: usize = 3;

/// A pattern, its flags and an input.
struct Case {
    flags: u32,
    regex: String,
    input: Vec<u16>,
}

impl Case {
    fn new(regex: &str, input: &str, flags: u32) -> Self {
        Self {
            flags,
            regex: regex.to_string(),
            input: input.encode_utf16().collect(),
        }
    }
}

fn hex(units: &[u16]) -> String {
    units.iter().fold(String::new(), |mut out, unit| {
        write!(out, "{unit:04x}").expect("a String takes any text");
        out
    })
}

fn units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// The oracle's answers to `cases`.
fn java(cases: &[Case]) -> Vec<String> {
    let file = tempfile::NamedTempFile::new().expect("a temporary file");
    let lines: String = cases.iter().fold(String::new(), |mut out, case| {
        let regex = hex(&units(&case.regex));
        writeln!(out, "{}\t{regex}\t{}", case.flags, hex(&case.input))
            .expect("a String takes any text");
        out
    });
    std::fs::write(file.path(), lines).expect("write the cases");
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/java-regex/JavaRegexOracle.java");
    let output = jvm_fixture::launch(
        Command::new("java")
            .args(["-Xmx1g", "-Xss2m"])
            .arg(source)
            .arg(file.path()),
    )
    .output()
    .expect("a JDK 25 is required to run the regex oracle");
    assert!(
        output.status.success(),
        "JavaRegexOracle failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).expect("the oracle prints ASCII");
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some("25"), "the oracle is JDK 25");
    let answers: Vec<String> = lines.map(str::to_string).collect();
    assert_eq!(answers.len(), cases.len());
    answers
}

/// `JavaRegexOracle.groups`.
fn groups(out: &mut String, m: &JavaMatcher, matched: bool) {
    if !matched {
        out.push('-');
        return;
    }
    for g in 0..=m.group_count() as i32 {
        let separator = if g == 0 { "" } else { ";" };
        let (start, end) = (m.start_group(g).unwrap(), m.end_group(g).unwrap());
        write!(out, "{separator}{start},{end}").expect("a String takes any text");
    }
}

/// `JavaRegexOracle.run` over a pattern that compiled: a panic that names a
/// Java exception stands for that exception.
fn answer(p: &JavaPattern, input: &[u16]) -> String {
    catch_unwind(AssertUnwindSafe(|| results(p, input))).unwrap_or_else(|payload| {
        let message = payload
            .downcast_ref::<String>()
            .filter(|message| message.starts_with("java."))
            .unwrap_or_else(|| panic!("/{}/ panicked", p.regex));
        let class = message.split(':').next().unwrap_or_default();
        format!("THROW|{class}")
    })
}

/// The results of [`answer`].
fn results(p: &JavaPattern, input: &[u16]) -> String {
    let mut out = format!("OK|{}|", p.group_count());
    let mut m = p.matcher(input);
    let mut found = true;
    for _ in 0..MAX_FINDS {
        if !found {
            break;
        }
        found = m.find();
        groups(&mut out, &m, found);
        out.push(' ');
    }
    let again = m.find();
    groups(&mut out, &m, again);
    out.push('|');
    let mut m = p.matcher(input);
    let matched = m.matches();
    groups(&mut out, &m, matched);
    out.push(' ');
    let found = m.find();
    groups(&mut out, &m, found);
    for limit in [0, -1, 2] {
        out.push('|');
        for part in p.split(input, limit) {
            out.push_str(&hex(&part));
            out.push(',');
        }
    }
    out.push('|');
    out.push_str(&hex(&p.matcher(input).replace_all("<$0>").unwrap()));
    if p.group_count() > 0 {
        out.push('|');
        out.push_str(&hex(&p.matcher(input).replace_all("$1").unwrap()));
    }
    out
}

/// What a comparison covered.
#[derive(Debug, Default)]
struct Coverage {
    errors: usize,
    slow: usize,
    /// Cases whose match throws.
    thrown: usize,
    /// Cases `fancy-regex` answered, and those of them with a match.
    fast: usize,
    fast_matched: usize,
    /// Cases only the units engine can answer, and those with a match.
    units: usize,
    units_matched: usize,
}

/// Compares both routes with the oracle over `cases`.
fn compare(cases: &[Case]) -> Coverage {
    let mut coverage = Coverage::default();
    let mut differences = Vec::new();
    for (case, expected) in cases.iter().zip(java(cases)) {
        if expected == "SLOW" {
            coverage.slow += 1;
            continue;
        }
        let mut check = |route: &str, actual: String| {
            if actual != expected {
                differences.push(format!(
                    "{route} /{}/ flags {} on {:?}\n  java {expected}\n  rust {actual}",
                    case.regex.escape_debug(),
                    case.flags,
                    String::from_utf16_lossy(&case.input)
                ));
            }
        };
        let compiled = catch_unwind(|| JavaPattern::compile(&case.regex, case.flags));
        let Ok(compiled) = compiled else {
            check("compile", "panic".to_string());
            continue;
        };
        let pattern = match compiled {
            Ok(pattern) => pattern,
            Err(error) => {
                coverage.errors += 1;
                check(
                    "compile",
                    format!(
                        "ERR|java.util.regex.PatternSyntaxException|{}",
                        hex(&units(&error.to_string()))
                    ),
                );
                continue;
            }
        };
        // Any find: the first result of the third field is a match.
        let matched =
            expected.starts_with("OK|") && !expected.split('|').nth(2).unwrap().starts_with('-');
        let surrogates = case.input.iter().any(|unit| unit & 0xF800 == 0xD800);
        if pattern.fast.is_some() && !surrogates {
            coverage.fast += 1;
            coverage.fast_matched += usize::from(matched);
            check("fancy-regex", answer(&pattern, &case.input));
        } else {
            coverage.units += 1;
            coverage.units_matched += usize::from(matched);
        }
        let units_only = JavaPattern {
            fast: None,
            ..pattern.clone()
        };
        check("units", answer(&units_only, &case.input));
        if expected.starts_with("THROW|") {
            coverage.thrown += 1;
            continue;
        }
        // The shortcuts over a `&str` answer as the matcher does.
        if let Ok(text) = String::from_utf16(&case.input) {
            let mut m = pattern.matcher(&case.input);
            assert_eq!(pattern.matches(&text), m.matches(), "{:?}", case.regex);
            m.reset();
            let found = m.find().then(|| m.group_texts());
            assert_eq!(pattern.find_groups(&text), found, "{:?}", case.regex);
        }
    }
    assert!(
        differences.is_empty(),
        "{} of {} cases differ from JDK 25:\n{}",
        differences.len(),
        cases.len(),
        differences[..differences.len().min(40)].join("\n")
    );
    coverage
}

/// One case per construct whose answer the two engines or a translation can
/// get wrong: groups kept from an earlier iteration or a failed look-around,
/// look-behind over unbounded bodies, surrogate halves, empty matches between
/// surrogates, `\G`, canonical equivalence, grapheme clusters, counted
/// repetitions of empty bodies, and the messages of refused patterns.
#[test]
fn fixed_cases_equal_jdk_25() {
    let mut cases: Vec<Case> = [
        (r"(?<!\B.?)", "bbab"),
        (r"(?<=(?<=b)b?)", "bbab"),
        (r"(?<=(?=a)[ab]{1,2})", "bbab"),
        (r"(?<=(?:^|a)b?)b", "abbb"),
        (r"(?<=^|\s)b", "b bab b"),
        (r"((.)b)*.b", "abab"),
        (r"(?:(.){2})*ab", "ababab"),
        (r"(?:((.)b)*?x|.)", "ab"),
        (r"(?:(?:(a)b){2}|.)+", "abac"),
        (r"a+b?a+", "a aa aba"),
        (r"\d+\.?\d+", "5 12 1.5"),
        (r"(a+?)*", "caab"),
        (r"(?:a+(?:ba+)?)+", "ababa"),
        (r"\Qé1\E{2", "é12"),
        (r"(?<=\Q1a2é\E+)", "a"),
        (r"a{2}{3}", "aaaaaaa"),
        (r"a+{0}b", "aab"),
        (r"a?{1,3}+b", "ab"),
        (r"(a*{2})b\1", "aabaa"),
        (r"(?i)a*{2}?B", "AAb"),
        (r"a|{3}", "ba"),
        (r"(?<=a{1}{2})b", "ab"),
        (r"a{0}{2}b", "ab"),
        (r"\X*\b{g}b", "abaa"),
        (r"b?\b{g}a", "baab"),
        (r"(?:(a)*b)*", "aabab"),
        (r"(?:(a)+b)*", "aabab"),
        (r"(?:(a){2,3}b)*", "aaabaab"),
        (r"(?:(a)*?b)*", "aabab"),
        (r"(?:(a)*b)+", "aabab"),
        (r"(?!(a))|a", "a"),
        (r"(?=(a))b|a", "a"),
        (r"(?>(a))b|a", "a"),
        (r"(a)?+b|a", "a"),
        (r"(?<=a+b+)c", "aabbc"),
        (r"(?<=ab+)c", "abbc"),
        (r"(?<=a+)c", "aac"),
        (r"(?<=\X)c", "ac"),
        (r"(?<=b{0,2147483647})c", "bbc"),
        (r"(?<=ab{0,2147483647})c", "abbc"),
        (r"(?<=ab{0,})c", "abbc"),
        (r"[^\x{1F600}]b", "a😀b"),
        (r".b", "a😀b"),
        (r"\uDE00", "😀"),
        (r"[\uDE00]", "😀"),
        (r"\uD83D", "😀"),
        (r"\uD83D\uDE00", "😀"),
        (r"x*", "a😀b"),
        (r"", "a😀b"),
        (r"\b", "a😀b"),
        (r"(?c)[\u00e9]", "xe\u{301}y"),
        (r"\Ga", "aab a"),
        (r"\G", "abc"),
        (r"(?:(?:a?){2}){3}", "aab"),
        (r"(?:x|\b){3}", "xa b"),
        (r"a\", "a"),
        (r"(?x)a\ b", "a b"),
        (r"(?$a)", "a"),
        (r"[\v-a]", "b"),
        (r"\N{LATIN SMALL LETTER A", "a"),
        (r"\N{LATIN SMALL LETTER A}", "ba"),
        (r"\b{g}", "a\u{308}b"),
        (r"(?:a?|b){2,5}", "aabab"),
        (r"(?:a?|b){2,5}?", "aab"),
        (r"(?:(?:\b|x|$)y?){2}+", "xy x"),
        (r"(?<!y)(?:x|(?=x)){24}(?=b)", "xxxb"),
        (r"(a?){3}\1", "aaaa"),
        (r"(x|){2,3}?", "xxx"),
        (r"(?:(a)|){0,3}+b", "aab"),
        (r"(?>(a)|){2}", "aa"),
        (r"(?:(?:a?)*){2}", "aa"),
        (r"(a)(?:\1|x){2,}", "aaxa"),
        (r"(?<n>a)\k<n>|\k<n>b", "aab b"),
        (r"(?i)(\u00e9)\1", "éÉéé"),
        (r"(?iu)(\u00e9)\1", "éÉéé"),
    ]
    .iter()
    .map(|(regex, input)| Case::new(regex, input, 0))
    .collect();
    cases.extend([
        Case::new(r"\u00e9", "xe\u{301}yé", CANON_EQ),
        Case::new("e\u{301}", "é e\u{301}", CANON_EQ),
        Case::new("[é]", "e\u{301}", CANON_EQ),
        Case::new(
            "a\u{323}\u{301}b",
            "\u{1ea1}\u{301}b a\u{301}\u{323}b a\u{323}\u{301}b á\u{323}b",
            CANON_EQ,
        ),
        Case::new("(? :a)", "a", COMMENTS),
        Case::new(r".\b{g}", "\r\u{308}\u{308}", DOTALL),
    ]);
    // An unpaired surrogate in the input, which a Rust string cannot hold.
    for regex in [".", r"\uD83D", r"\uDE00", r"[^a]", r"\W", r"\x{1F600}", "a"] {
        for input in [&[0xD83D, 0x61][..], &[0xDE00, 0xD83D], &[0x61, 0xD83D]] {
            cases.push(Case {
                flags: 0,
                regex: regex.to_string(),
                input: input.to_vec(),
            });
        }
    }
    let coverage = compare(&cases);
    assert_eq!(coverage.slow, 0);
    assert!(coverage.fast > 5 && coverage.units > 30, "{coverage:?}");
}

/// `SplitMix64`.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

/// The characters of patterns and inputs: `a`, `b` and `c` often, so that
/// patterns match, then cases that fold in special ways, combining marks,
/// supplementary characters and line terminators.
const COMMON: &[&str] = &["a", "b", "c", "a", "b"];
const RARE: &[&str] = &[
    "A",
    "B",
    "1",
    "_",
    " ",
    "-",
    "é",
    "É",
    "ß",
    "\u{1e9e}",
    "k",
    "\u{212a}",
    "s",
    "\u{17f}",
    "\u{130}",
    "\u{131}",
    "σ",
    "ς",
    "e",
    "\u{301}",
    "\u{323}",
    "\n",
    "\r",
    "\u{85}",
    "\u{2028}",
    "😀",
    "😁",
    "𝒳",
    "𐐀",
    "𐐨",
    "가",
    "\u{200d}",
    "\u{1f1e6}",
];

fn character(rng: &mut Rng) -> &'static str {
    if rng.one_in(3) {
        rng.pick(RARE)
    } else {
        rng.pick(COMMON)
    }
}

/// A grammar of patterns; `groups` counts the capturing groups opened.
struct Generator<'r> {
    rng: &'r mut Rng,
    groups: usize,
    named: usize,
}

impl Generator<'_> {
    fn alternation(&mut self, depth: usize, out: &mut String) {
        let branches = if self.rng.one_in(3) {
            2 + self.rng.below(2)
        } else {
            1
        };
        for i in 0..branches {
            if i > 0 {
                out.push('|');
            }
            // An empty branch now and then.
            for _ in 0..self.rng.below(4).max(usize::from(!self.rng.one_in(6))) {
                self.quantified(depth, out);
            }
        }
    }

    fn quantified(&mut self, depth: usize, out: &mut String) {
        self.atom(depth, out);
        if self.rng.one_in(2) {
            return;
        }
        match self.rng.below(7) {
            0 | 1 => out.push('*'),
            2 => out.push('+'),
            3 | 4 => out.push('?'),
            _ => {
                let min = self.rng.below(4);
                let max = min + self.rng.below(3);
                match self.rng.below(3) {
                    0 => write!(out, "{{{min}}}"),
                    1 => write!(out, "{{{min},}}"),
                    _ => write!(out, "{{{min},{max}}}"),
                }
                .expect("a String takes any text");
            }
        }
        out.push_str(self.rng.pick(&["", "", "", "?", "?", "+"]));
    }

    fn atom(&mut self, depth: usize, out: &mut String) {
        if depth > 0 && self.rng.one_in(3) {
            return self.group(depth - 1, out);
        }
        match self.rng.below(20) {
            0..=8 => self.literal(out),
            9..=11 => self.class(1, out),
            12 | 13 => out.push('.'),
            14 | 15 => out.push_str(self.rng.pick(&[
                r"\d",
                r"\w",
                r"\s",
                r"\D",
                r"\W",
                r"\S",
                r"\h",
                r"\H",
                r"\v",
                r"\V",
                r"\R",
                r"\X",
                r"\p{L}",
                r"\p{Lu}",
                r"\P{L}",
                r"\p{IsAlphabetic}",
                r"\p{InGreek}",
                r"\p{Punct}",
                r"\p{javaLowerCase}",
                r"\p{Lower}",
                r"\p{IsLatin}",
                r"\pM",
                r"\p{Alnum}",
            ])),
            16 | 17 => out.push_str(
                self.rng
                    .pick(&["^", "$", r"\A", r"\z", r"\Z", r"\b", r"\B", r"\G", r"\b{g}"]),
            ),
            _ if self.named > 0 && self.rng.one_in(3) => {
                let name = self.rng.below(self.named);
                write!(out, r"\k<n{name}>").expect("a String takes any text");
            }
            _ if self.groups > 0 => {
                let group = 1 + self.rng.below(self.groups);
                write!(out, r"\{group}").expect("a String takes any text");
            }
            _ => self.literal(out),
        }
    }

    fn literal(&mut self, out: &mut String) {
        match self.rng.below(12) {
            0 => out.push_str(self.rng.pick(&[
                r"\uD83D",
                r"\uDE00",
                r"\uD83D\uDE00",
                r"\x{1F600}",
                r"\x61",
                r"\t",
                r"\n",
                r"\e",
                r"\u0061",
                r"\0141",
                r"\cA",
                r"\.",
                r"\\",
                r"\N{LATIN SMALL LETTER A}",
            ])),
            1 => write!(out, r"\Q{}\E", character(self.rng)).expect("a String takes any text"),
            _ => out.push_str(character(self.rng)),
        }
    }

    fn class(&mut self, depth: usize, out: &mut String) {
        out.push('[');
        if self.rng.one_in(3) {
            out.push('^');
        }
        for _ in 0..1 + self.rng.below(3) {
            match self.rng.below(9) {
                0 => out.push_str(self.rng.pick(&["a-c", "a-b", "A-C", "😀-😂", "à-ÿ", "0-9"])),
                1 => out.push_str(self.rng.pick(&[
                    r"\w", r"\W", r"\d", r"\D", r"\s", r"\S", r"\p{Lu}", r"\P{L}", r"\h",
                ])),
                2 if depth > 0 => self.class(depth - 1, out),
                3 => {
                    out.push_str("&&");
                    self.class(0, out);
                }
                4 => out.push_str(self.rng.pick(&[r"\uD83D", r"\uDE00", r"\x{1F600}", r"\n"])),
                _ => out.push_str(character(self.rng)),
            }
        }
        out.push(']');
    }

    fn group(&mut self, depth: usize, out: &mut String) {
        match self.rng.below(12) {
            0..=4 => {
                out.push('(');
                self.alternation(depth, out);
                self.groups += 1;
            }
            5 => {
                write!(out, "(?<n{}>", self.named).expect("a String takes any text");
                self.alternation(depth, out);
                self.groups += 1;
                self.named += 1;
            }
            kind => {
                out.push_str(match kind {
                    6 => "(?>",
                    7 => "(?=",
                    8 => "(?!",
                    9 => self.rng.pick(&["(?<=", "(?<!"]),
                    10 => self
                        .rng
                        .pick(&["(?i:", "(?s:", "(?m:", "(?iu:", "(?x:", "(?-i:"]),
                    _ => "(?:",
                });
                self.alternation(depth, out);
            }
        }
        out.push(')');
    }
}

/// A random pattern of the grammar, sometimes under a leading flag.
fn pattern(rng: &mut Rng) -> String {
    let mut out = String::new();
    if rng.one_in(5) {
        out.push_str(rng.pick(&[
            "(?i)", "(?s)", "(?m)", "(?iu)", "(?U)", "(?d)", "(?x)", "(?md)", "(?iU)",
        ]));
    }
    Generator {
        rng,
        groups: 0,
        named: 0,
    }
    .alternation(3, &mut out);
    out
}

/// A string of the syntax's own characters: mostly a pattern Java refuses.
fn soup(rng: &mut Rng) -> String {
    const PIECES: &[&str] = &[
        "(", ")", "[", "]", "{", "}", "\\", "*", "+", "?", "|", "^", "$", ".", "&&", "-", ",", ":",
        "=", "!", "<", ">", "#", " ", "0", "1", "2", "a", "b", "k", "p", "P", "Q", "E", "N", "x",
        "u", "c", "G", "X", "R", "(?", "(?<", "\\p{", "\\x{", "\\k<", "[^", "😀", "a", "b",
    ];
    (0..1 + rng.below(8)).map(|_| rng.pick(PIECES)).collect()
}

/// A random input; the halves of a pair may come alone.
fn input(rng: &mut Rng) -> Vec<u16> {
    let ascii = rng.one_in(2);
    let mut out = Vec::new();
    for _ in 0..rng.below(9) {
        if ascii {
            out.extend(rng.pick(COMMON).encode_utf16());
        } else if rng.one_in(12) {
            out.push(if rng.one_in(2) { 0xD83D } else { 0xDE00 });
        } else {
            out.extend(character(rng).encode_utf16());
        }
    }
    out
}

fn seed(shard: u64) -> Rng {
    let seed = std::env::var("RUCENE_REGEX_SEED")
        .ok()
        .and_then(|seed| seed.parse().ok())
        .unwrap_or(23_u64);
    Rng(seed.wrapping_mul(1_000).wrapping_add(shard))
}

/// The random cases of one shard.
fn random_cases(shard: u64) {
    let mut rng = seed(shard);
    let mut cases = Vec::with_capacity(PATTERNS * INPUTS);
    for _ in 0..PATTERNS {
        let regex = pattern(&mut rng);
        let flags = if rng.one_in(4) {
            // Any combination of the flags but LITERAL (0x10), which the port
            // does not take; canonical equivalence is rare, as it is in use.
            let flags = rng.next() as u32 & 0x16F;
            flags | if rng.one_in(4) { CANON_EQ } else { 0 }
        } else {
            0
        };
        for _ in 0..INPUTS {
            cases.push(Case {
                flags,
                regex: regex.clone(),
                input: input(&mut rng),
            });
        }
    }
    let coverage = compare(&cases);
    eprintln!("{coverage:?}");
    assert!(coverage.slow * 100 < cases.len(), "{coverage:?}");
    assert!(coverage.fast_matched * 10 > cases.len(), "{coverage:?}");
    assert!(coverage.units_matched * 10 > cases.len(), "{coverage:?}");
}

#[test]
fn random_cases_equal_jdk_25_shard_0() {
    random_cases(0);
}

#[test]
fn random_cases_equal_jdk_25_shard_1() {
    random_cases(1);
}

#[test]
fn random_cases_equal_jdk_25_shard_2() {
    random_cases(2);
}

#[test]
fn random_cases_equal_jdk_25_shard_3() {
    random_cases(3);
}

/// The same pattern accepted, or refused with the same message, for strings
/// of syntax characters.
#[test]
fn syntax_errors_equal_jdk_25() {
    let mut rng = seed(4);
    let cases: Vec<Case> = (0..PATTERNS * INPUTS)
        .map(|_| Case {
            flags: if rng.one_in(6) { COMMENTS } else { 0 },
            regex: soup(&mut rng),
            input: input(&mut rng),
        })
        .collect();
    let coverage = compare(&cases);
    eprintln!("{coverage:?}");
    assert!(coverage.errors * 3 > cases.len(), "{coverage:?}");
}

/// Look-behinds that mix zero-width conditions with parts of varying length,
/// of which the random grammar writes few.
#[test]
fn look_behinds_equal_jdk_25() {
    const PARTS: &[&str] = &[
        "a",
        "b",
        "[ab]",
        "b?",
        "[ab]{1,2}",
        "a{2}",
        "(?:a|bb)",
        "(?:a|b)",
        "\\b",
        "\\B",
        "^",
        "$",
        "(?=a)",
        "(?!b)",
        "(?<=b)",
        "(?<!a)",
        "(?>a?)",
        "b?+",
        "a??",
        "\\s?",
        "(?:^|a)",
    ];
    const INPUTS: &[&str] = &["a", "ab", "bbab", "abba", "a ab b", "bbbababa", "b\nab"];
    let mut rng = seed(6);
    let mut cases = Vec::new();
    for _ in 0..4_000 {
        let mut regex = rng.pick(&["(?<=", "(?<!"]).to_string();
        for part in 0..1 + rng.below(4) {
            if part > 0 && rng.one_in(4) {
                regex.push('|');
            }
            regex.push_str(rng.pick(PARTS));
        }
        regex.push(')');
        regex.push_str(rng.pick(&["", "a", "b", "."]));
        let flags = if rng.one_in(3) { super::MULTILINE } else { 0 };
        for _ in 0..3 {
            cases.push(Case::new(&regex, rng.pick(INPUTS), flags));
        }
    }
    let coverage = compare(&cases);
    assert!(
        coverage.fast_matched > 1_000 && coverage.units_matched > 1_000,
        "{coverage:?}"
    );
}

/// Repetitions beside and inside one another, with groups in them:
/// `fancy-regex` rewrites the unbounded ones, Java keeps the groups of
/// iterations it gives back, and the random grammar seldom writes either.
#[test]
fn adjacent_repetitions_equal_jdk_25() {
    const UNBOUNDED: &[&str] = &["+", "*", "+", "*", "+?", "*?", "++", "*+"];
    const MIDDLE: &[&str] = &["?", "*", "??", "*?", "{0,2}", "{0,2}?", "?+", ""];
    const INPUTS: &[&str] = &[
        "a", "ab", "aab", "abb", "aba", "abab", "ababa", "aabaab", "abbaaba",
    ];
    let mut rng = seed(5);
    let mut cases = Vec::new();
    for _ in 0..6_000 {
        let x = rng.pick(&["a", "[ab]", "(a)", "(?:ab)", "(?:a|ab)"]);
        let y = rng.pick(&["b", "[ab]", "a", "(b)", "(?:ba)"]);
        let (p, q, r) = (rng.pick(UNBOUNDED), rng.pick(MIDDLE), rng.pick(UNBOUNDED));
        let outer = rng.pick(UNBOUNDED);
        let body = match rng.below(7) {
            0 => format!("{x}{p}{y}{q}{x}{r}"),
            1 => format!("(?:{x}{p}{y}{q}{x}{r}){outer}"),
            2 => format!("(?:{x}{p}(?:{y}{q}{x}{r})?){outer}"),
            3 => format!("({x}{p}){outer}"),
            4 => format!("(({x}){y}){outer}"),
            5 => format!("(?:({x}){{1,2}}({y}){{2}}{x}){outer}"),
            _ => format!("(?:({x}{p}){r}){outer}"),
        };
        let regex = body + rng.pick(&["", "b", "$", "(?=b)"]);
        for _ in 0..3 {
            cases.push(Case::new(&regex, rng.pick(INPUTS), 0));
        }
    }
    let coverage = compare(&cases);
    assert!(
        coverage.fast_matched > 1_000 && coverage.units_matched > 1_000,
        "{coverage:?}"
    );
}
