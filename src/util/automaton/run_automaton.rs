//! Port of `org.apache.lucene.util.automaton.RunAutomaton` and
//! `org.apache.lucene.util.automaton.ByteRunnable`.

use crate::error::{LuceneError, Result};
use crate::util::{Accountable, FixedBitSet, RamUsageEstimator};

use super::automaton::{append_char_string, throw_array_index, Automaton, Transition};
use std::sync::Arc;

/// A runnable automaton accepting a byte array as input.
///
/// Equivalent to `org.apache.lucene.util.automaton.ByteRunnable`.
///
/// # Divergence from Lucene 10.6.1
///
/// Lucene names the two methods `getSize()` and `run(byte[], int, int)`. This port
/// keeps the pre-existing Rucene names [`ByteRunnable::size`] and
/// [`ByteRunnable::run`] (the latter taking a slice, which already carries the
/// offset and length); [`ByteRunnable::run_range`] is the literal counterpart of the
/// Java signature.
pub trait ByteRunnable {
    /// Returns the state obtained by reading the given byte from the given state.
    ///
    /// Returns `-1` if there is no such state.
    fn step(&self, state: i32, c: i32) -> i32;

    /// Returns the acceptance status for the given state.
    fn is_accept(&self, state: i32) -> bool;

    /// Returns the number of states this automaton has.
    ///
    /// Note this may not be an accurate number in the case of an NFA.
    fn size(&self) -> i32;

    /// Returns true if the given byte slice is accepted by this automaton.
    fn run(&self, s: &[u8]) -> bool {
        self.run_range(s, 0, s.len())
    }

    /// Returns true if `s[offset..offset + length]` is accepted by this automaton.
    fn run_range(&self, s: &[u8], offset: usize, length: usize) -> bool {
        let mut p = 0i32;
        let l = offset + length;
        for &b in &s[offset..l] {
            p = self.step(p, i32::from(b));
            if p == -1 {
                return false;
            }
        }
        self.is_accept(p)
    }
}

/// Finite-state automaton with a fast run operation. The initial state is always 0.
///
/// Equivalent to `org.apache.lucene.util.automaton.RunAutomaton`. Lucene declares it
/// abstract and derives `ByteRunAutomaton` and `CharacterRunAutomaton` from it; this
/// port makes it a concrete struct that those two types wrap, because Rust has no
/// implementation inheritance.
#[derive(Clone, Debug)]
pub struct RunAutomaton {
    /// Shared with whoever built this table, as the Java reference is.
    automaton: Arc<Automaton>,
    alphabet_size: i32,
    size: i32,
    accept: FixedBitSet,
    /// `delta(state, c) = transitions[state * points.len() + get_char_class(c)]`
    transitions: Vec<i32>,
    /// Char interval start points.
    points: Vec<i32>,
    /// Map from char number to class.
    classmap: Vec<i32>,
}

impl RunAutomaton {
    /// Constructs a new `RunAutomaton` from a deterministic [`Automaton`].
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) if the automaton is not
    /// deterministic.
    pub fn new(a: impl Into<Arc<Automaton>>, alphabet_size: i32) -> Result<Self> {
        Self::from_shared(a.into(), alphabet_size)
    }

    fn from_shared(a: Arc<Automaton>, alphabet_size: i32) -> Result<Self> {
        if !a.is_deterministic() {
            return Err(LuceneError::illegal_argument(
                "Automaton must be deterministic".to_string(),
            ));
        }
        let points = a.get_start_points();
        let size = a.get_num_states().max(1);
        let mut accept = FixedBitSet::new(size as usize);
        let mut transitions = vec![-1i32; size as usize * points.len()];
        let mut transition = Transition::new();
        for n in 0..size {
            if a.is_accept(n) {
                accept.set(n as usize);
            }
            transition.source = n;
            transition.transition_upto = -1;
            for (c, &point) in points.iter().enumerate() {
                let dest = a.next(&mut transition, point);
                debug_assert!(dest == -1 || dest < size);
                transitions[n as usize * points.len() + c] = dest;
            }
        }

        // Set alphabet table for optimal run performance.
        let mut classmap = vec![0i32; 256.min(alphabet_size).max(0) as usize];
        let mut i = 0usize;
        for (j, slot) in classmap.iter_mut().enumerate() {
            if i + 1 < points.len() && j as i32 == points[i + 1] {
                i += 1;
            }
            *slot = i as i32;
        }

        Ok(Self {
            automaton: a,
            alphabet_size,
            size,
            accept,
            transitions,
            points,
            classmap,
        })
    }

    /// Returns the number of states in the automaton.
    pub fn get_size(&self) -> i32 {
        self.size
    }

    /// Returns the number of states in the automaton.
    ///
    /// Rucene name for `getSize()`.
    pub fn size(&self) -> i32 {
        self.size
    }

    /// Returns the acceptance status for the given state.
    pub fn is_accept(&self, state: i32) -> bool {
        self.accept.get(state as usize)
    }

    /// Returns the array of codepoint class interval start points.
    pub fn get_char_intervals(&self) -> &[i32] {
        &self.points
    }

    /// Returns the source automaton used to build this table.
    pub fn automaton(&self) -> &Arc<Automaton> {
        &self.automaton
    }

    /// Returns the accept states (Java's `protected` field `accept`); public
    /// so that the test framework can model the Java object.
    pub fn accept(&self) -> &FixedBitSet {
        &self.accept
    }

    /// Returns the transition table (Java's `protected` field `transitions`);
    /// public so that the test framework can model the Java object.
    pub fn transitions(&self) -> &[i32] {
        &self.transitions
    }

    /// Returns the map from char number to class (Java's package-private
    /// field `classmap`); public so that the test framework can model the Java
    /// object.
    pub fn classmap(&self) -> &[i32] {
        &self.classmap
    }

    /// Gets the character class of the given codepoint.
    pub(crate) fn get_char_class(&self, c: i32) -> i32 {
        // binary search
        let mut a = 0usize;
        let mut b = self.points.len();
        while b - a > 1 {
            let d = (a + b) >> 1;
            match self.points[d].cmp(&c) {
                std::cmp::Ordering::Greater => b = d,
                std::cmp::Ordering::Less => a = d,
                std::cmp::Ordering::Equal => return d as i32,
            }
        }
        a as i32
    }

    /// Returns the state obtained by reading the given char from the given state.
    ///
    /// Returns `-1` if no such state is obtained. (If the original [`Automaton`] had
    /// no dead states, `-1` is returned here if and only if a dead state is entered
    /// in an equivalent automaton with a total transition function.)
    ///
    /// # Panics
    ///
    /// With Java's `ArrayIndexOutOfBoundsException` for a state that does not
    /// exist, such as the `-1` a previous call returned.
    pub fn step(&self, state: i32, c: i32) -> i32 {
        debug_assert!(c < self.alphabet_size);
        let class = if c as usize >= self.classmap.len() {
            self.get_char_class(c)
        } else {
            self.classmap[c as usize]
        };
        let index = state
            .wrapping_mul(self.points.len() as i32)
            .wrapping_add(class);
        match self.transitions.get(index as usize) {
            Some(&next) => next,
            None => throw_array_index(index, self.transitions.len()),
        }
    }
}

impl RunAutomaton {
    /// Shallow size of the Java class, the fixed part of
    /// [`RunAutomaton::ram_bytes_used`].
    ///
    /// Equivalent to the private `RunAutomaton.BASE_RAM_BYTES`, which Java
    /// computes as `RamUsageEstimator.shallowSizeOfInstance(RunAutomaton.class)`:
    /// an object header, the `int` fields `alphabetSize` and `size`, and the
    /// references `automaton`, `accept`, `transitions`, `points` and `classmap`.
    /// Measured against `lucene-core-10.5.0.jar` on a JVM with compressed
    /// references, that is 40 bytes.
    const BASE_RAM_BYTES: i64 = RamUsageEstimator::align_object_size(
        RamUsageEstimator::NUM_BYTES_OBJECT_HEADER
            + 2 * 4
            + 5 * RamUsageEstimator::NUM_BYTES_OBJECT_REF,
    );
}

impl Accountable for RunAutomaton {
    /// Returns an estimate of the heap this run automaton occupies.
    ///
    /// Equivalent to `org.apache.lucene.util.automaton.RunAutomaton#ramBytesUsed`
    /// (`RunAutomaton.java:206-213`): the shallow size of the class plus the
    /// accept bit set, the source automaton, and the `classmap`, `points` and
    /// `transitions` arrays. Java reaches the first two through
    /// `Accountable.ramBytesUsed()` and `RamUsageEstimator.sizeOfObject`, which
    /// dispatches to the same method for an `Accountable`.
    fn ram_bytes_used(&self) -> i64 {
        Self::BASE_RAM_BYTES
            + self.accept.ram_bytes_used()
            + self.automaton.ram_bytes_used()
            + RamUsageEstimator::size_of_int(&self.classmap)
            + RamUsageEstimator::size_of_int(&self.points)
            + RamUsageEstimator::size_of_int(&self.transitions)
    }
}

impl std::fmt::Display for RunAutomaton {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut b = String::new();
        b.push_str("initial state: 0\n");
        for i in 0..self.size {
            b.push_str(&format!("state {}", i));
            if self.accept.get(i as usize) {
                b.push_str(" [accept]:\n");
            } else {
                b.push_str(" [reject]:\n");
            }
            for j in 0..self.points.len() {
                let k = self.transitions[i as usize * self.points.len() + j];
                if k != -1 {
                    let min = self.points[j];
                    let max = if j + 1 < self.points.len() {
                        self.points[j + 1] - 1
                    } else {
                        self.alphabet_size
                    };
                    b.push(' ');
                    append_char_string(min, &mut b);
                    if min != max {
                        b.push('-');
                        append_char_string(max, &mut b);
                    }
                    b.push_str(&format!(" -> {}\n", k));
                }
            }
        }
        f.write_str(&b)
    }
}

impl PartialEq for RunAutomaton {
    fn eq(&self, other: &Self) -> bool {
        self.alphabet_size == other.alphabet_size
            && self.size == other.size
            && self.points == other.points
            && self.accept == other.accept
            && self.transitions == other.transitions
    }
}

impl Eq for RunAutomaton {}

impl RunAutomaton {
    /// Java's `RunAutomaton.hashCode()`, reproduced exactly.
    ///
    /// Java hashes only three of the five fields [`PartialEq`] compares —
    /// `alphabetSize`, `points.length` and `size` — which keeps the contract
    /// (equal automata agree on all five, hence on these three) while staying
    /// cheap.
    pub fn hash_code(&self) -> i32 {
        const PRIME: i32 = 31;
        let mut result: i32 = 1;
        result = PRIME.wrapping_mul(result).wrapping_add(self.alphabet_size);
        result = PRIME
            .wrapping_mul(result)
            .wrapping_add(self.points.len() as i32);
        result = PRIME.wrapping_mul(result).wrapping_add(self.size);
        result
    }
}

impl std::hash::Hash for RunAutomaton {
    /// Feeds the exact `i32` that [`RunAutomaton::hash_code`] computes, so this
    /// is consistent with [`PartialEq`].
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_i32(self.hash_code());
    }
}

impl ByteRunnable for RunAutomaton {
    fn step(&self, state: i32, c: i32) -> i32 {
        RunAutomaton::step(self, state, c)
    }

    fn is_accept(&self, state: i32) -> bool {
        RunAutomaton::is_accept(self, state)
    }

    fn size(&self) -> i32 {
        self.size
    }
}
