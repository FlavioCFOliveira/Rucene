//! Character classes over code points, unpaired surrogates included: the
//! `CharPredicate`s of `java.util.regex.Pattern` as the units engine tests
//! them.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError};

use super::unicode::in_ranges;
use super::{CharSet, Pred};

/// The class texts that hold the surrogates: `\p{C}`, whose
/// `Character.SURROGATE` part `regex-syntax` leaves out because it has no
/// surrogate code point. No other property the parser writes holds one.
const CLASSES_WITH_SURROGATES: &[&str] = &[r"[\p{gc=C}]"];

/// One page of 256 code points, one bit each.
type Page = [u64; 4];

/// A Unicode property, by the class `regex-syntax` gives it, so that both
/// engines read the same data.
///
/// The membership of a page of 256 code points is computed on the first test
/// inside it and kept: a test is two loads, whatever the property.
pub(super) struct Property {
    class: fancy_regex::Regex,
    surrogates: bool,
    planes: [OnceLock<Box<[OnceLock<Page>]>>; 17],
}

impl Property {
    /// The property of a class text, shared by every pattern that names it.
    /// The texts are the fixed ones the parser writes, so the table of them
    /// is bounded.
    pub(super) fn of(text: &str) -> Arc<Self> {
        static PROPERTIES: LazyLock<Mutex<HashMap<String, Arc<Property>>>> =
            LazyLock::new(Mutex::default);
        let mut properties = PROPERTIES.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(property) = properties.get(text) {
            return Arc::clone(property);
        }
        let property = Arc::new(Self {
            class: fancy_regex::Regex::new(text)
                .expect("INVARIANT: the class texts of the parser are valid classes"),
            surrogates: CLASSES_WITH_SURROGATES.contains(&text),
            planes: std::array::from_fn(|_| OnceLock::new()),
        });
        properties.insert(text.to_string(), Arc::clone(&property));
        property
    }

    fn page(&self, number: u32) -> Page {
        let mut page = [0; 4];
        let mut utf8 = [0; 4];
        for low in 0..256u32 {
            let holds = match char::from_u32(number << 8 | low) {
                Some(c) => self
                    .class
                    .is_match(c.encode_utf8(&mut utf8))
                    .expect("INVARIANT: a class runs no backtracking engine"),
                None => self.surrogates,
            };
            if holds {
                page[(low >> 6) as usize] |= 1 << (low & 63);
            }
        }
        page
    }

    /// Whether the property holds the code point `c`.
    #[inline]
    pub(super) fn is(&self, c: u32) -> bool {
        let pages = self.planes[(c >> 16) as usize]
            .get_or_init(|| (0..256).map(|_| OnceLock::new()).collect());
        let page = pages[(c >> 8 & 0xFF) as usize].get_or_init(|| self.page(c >> 8));
        bit(page, c & 0xFF)
    }
}

#[inline]
fn bit(page: &Page, low: u32) -> bool {
    page[(low >> 6) as usize] >> (low & 63) & 1 != 0
}

/// A predicate whose explicit sets are folded together, so that only the
/// Unicode properties are left to combine at each test.
enum Test {
    Set(CharSet),
    Property(Arc<Property>),
    Union(Vec<Test>),
    And(Box<(Test, Test)>),
    Not(Box<Test>),
}

impl Test {
    fn of(pred: &Pred, bits: &[[bool; 256]]) -> Self {
        match pred {
            Pred::Set(set, _) => Test::Set(set.clone()),
            Pred::Class(text) => Test::Property(Property::of(text)),
            Pred::Bits(index) => Test::Set(CharSet::of_bits(&bits[*index])),
            Pred::Union(members) => {
                let mut set = CharSet::default();
                let mut rest = Vec::new();
                for member in members {
                    match Test::of(member, bits) {
                        Test::Set(member) => {
                            for (lo, hi) in member.ranges {
                                set.add_range(lo, hi);
                            }
                        }
                        test => rest.push(test),
                    }
                }
                if rest.is_empty() {
                    return Test::Set(set);
                }
                if !set.ranges.is_empty() {
                    rest.push(Test::Set(set));
                }
                Test::Union(rest)
            }
            Pred::And(left, right) => match (Test::of(left, bits), Test::of(right, bits)) {
                (Test::Set(left), Test::Set(right)) => Test::Set(left.intersection(&right)),
                pair => Test::And(Box::new(pair)),
            },
            Pred::Not(inner) => match Test::of(inner, bits) {
                Test::Set(set) => Test::Set(set.complement()),
                Test::Not(inner) => *inner,
                test => Test::Not(Box::new(test)),
            },
        }
    }

    fn is(&self, c: u32) -> bool {
        match self {
            Test::Set(set) => in_ranges(&set.ranges, c),
            Test::Property(property) => property.is(c),
            Test::Union(members) => members.iter().any(|member| member.is(c)),
            Test::And(pair) => pair.0.is(c) && pair.1.is(c),
            Test::Not(inner) => !inner.is(c),
        }
    }
}

/// A compiled `CharPredicate`: the characters below U+0100 as a bitmap, the
/// others by the predicate.
pub(super) struct CharClass {
    low: Page,
    rest: Test,
}

impl CharClass {
    /// The class of `pred`, `bits` being the parser's `BitClass`es.
    pub(super) fn of(pred: &Pred, bits: &[[bool; 256]]) -> Self {
        let rest = Test::of(pred, bits);
        let mut low = [0; 4];
        for c in (0..256u32).filter(|&c| rest.is(c)) {
            low[(c >> 6) as usize] |= 1 << (c & 63);
        }
        Self { low, rest }
    }

    /// `CharPredicate.is(int)`.
    #[inline]
    pub(super) fn is(&self, c: u32) -> bool {
        if c < 256 {
            bit(&self.low, c)
        } else {
            self.rest.is(c)
        }
    }
}
