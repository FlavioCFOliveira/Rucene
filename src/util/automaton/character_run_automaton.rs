//! Port of `org.apache.lucene.util.automaton.CharacterRunAutomaton`.

use crate::error::Result;

use super::automaton::{Automaton, MAX_CODE_POINT};
use super::run_automaton::RunAutomaton;
use std::sync::Arc;

/// Automaton representation for matching Unicode code points.
///
/// Equivalent to `org.apache.lucene.util.automaton.CharacterRunAutomaton`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CharacterRunAutomaton {
    inner: RunAutomaton,
}

impl CharacterRunAutomaton {
    /// Constructs from a DFA.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument)
    /// if the automaton is not deterministic.
    pub fn new(a: impl Into<Arc<Automaton>>) -> Result<Self> {
        Ok(Self {
            inner: RunAutomaton::new(a, MAX_CODE_POINT + 1)?,
        })
    }

    /// Returns true if the given string is accepted by this automaton.
    pub fn run(&self, s: &str) -> bool {
        let mut p = 0i32;
        for cp in s.chars() {
            p = self.inner.step(p, cp as i32);
            if p == -1 {
                return false;
            }
        }
        self.inner.is_accept(p)
    }

    /// Returns true if the UTF-16 units `s[offset..offset + length]` are
    /// accepted by this automaton.
    ///
    /// Equivalent to `CharacterRunAutomaton.run(char[], int, int)`
    /// (`CharacterRunAutomaton.java:42-50`): one step per code point, read
    /// with `Character.codePointAt(s, i, l)`.
    pub fn run_chars(&self, s: &[u16], offset: usize, length: usize) -> bool {
        let mut p = 0i32;
        let l = offset + length;
        let mut i = offset;
        while i < l {
            let cp = crate::analysis::character_utils::code_point_at(s, i, l);
            p = self.inner.step(p, cp);
            if p == -1 {
                return false;
            }
            i += crate::analysis::character_utils::char_count(cp);
        }
        self.inner.is_accept(p)
    }

    /// Returns true if the UTF-16 units `s[offset..offset + length]` are
    /// accepted by this automaton.
    ///
    /// Equivalent to `CharacterRunAutomaton.run(char[], int, int)` over
    /// Java's `char`s: each step reads `Character.codePointAt(s, i, offset +
    /// length)`, so a surrogate pair is one code point and a lone surrogate
    /// stands for itself.
    pub fn run_units(&self, s: &[u16], offset: usize, length: usize) -> bool {
        let mut p = 0i32;
        let l = offset + length;
        let mut i = offset;
        while i < l {
            let cp = crate::analysis::character_utils::code_point_at(s, i, l);
            p = self.inner.step(p, cp);
            if p == -1 {
                return false;
            }
            i += crate::analysis::character_utils::char_count(cp);
        }
        self.inner.is_accept(p)
    }

    /// Returns a reference to the underlying run table.
    pub fn run_automaton(&self) -> &RunAutomaton {
        &self.inner
    }

    /// Returns the source automaton used to build this table.
    pub fn automaton(&self) -> &Arc<Automaton> {
        self.inner.automaton()
    }

    /// Returns the number of states in the automaton.
    pub fn size(&self) -> i32 {
        self.inner.size()
    }

    /// Returns the acceptance status for the given state.
    pub fn is_accept(&self, state: i32) -> bool {
        self.inner.is_accept(state)
    }

    /// Returns the state obtained by reading the given code point from the given
    /// state.
    pub fn step(&self, state: i32, c: i32) -> i32 {
        self.inner.step(state, c)
    }

    /// Returns the array of codepoint class interval start points.
    pub fn get_char_intervals(&self) -> &[i32] {
        self.inner.get_char_intervals()
    }
}
