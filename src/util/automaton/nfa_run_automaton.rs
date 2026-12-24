//! Port of `org.apache.lucene.util.automaton.NFARunAutomaton`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::internal::hppc::BitMixer;
use crate::util::{Accountable, ArrayUtil, RamUsageEstimator, SizedMap, SizedObject};

use super::automaton::{Automaton, Transition, TransitionAccessor, MAX_CODE_POINT};
use super::int_set::StateSet;
use super::operations::PointTransitionSet;
use super::run_automaton::ByteRunnable;

/// State ordinal of "no such state".
const MISSING: i32 = -1;

/// Initial length of Java's `dStates` array
/// (`dStates = new DState[10]`, `NFARunAutomaton.java:78`).
const INITIAL_D_STATES_LENGTH: usize = 10;

/// Marker for a transition that has not been determinized yet.
const NOT_COMPUTED: i32 = -2;

/// One lazily determinized DFA state, standing for a set of NFA states.
///
/// Equivalent to the private `NFARunAutomaton.DState`.
#[derive(Clone, Debug)]
struct DState {
    nfa_states: Vec<i32>,
    /// Lazily initialized the first time a caller wants to add a new transition.
    transitions: Option<Vec<i32>>,
    hash_code: i32,
    is_accept: bool,
    minimal_transition: Option<Transition>,
    computed_transitions: usize,
    outgoing_transitions: i32,
}

impl PartialEq for DState {
    /// Equivalent to `DState.equals(Object)`: equal hash codes and equal NFA
    /// state arrays (`NFARunAutomaton.java:437-443`).
    fn eq(&self, other: &Self) -> bool {
        self.hash_code == other.hash_code && self.nfa_states == other.nfa_states
    }
}

impl Eq for DState {}

impl DState {
    fn new(nfa_states: Vec<i32>, automaton: &Automaton) -> Self {
        debug_assert!(!nfa_states.is_empty());
        let mut hash_code = nfa_states.len() as i32;
        let mut is_accept = false;
        for &s in &nfa_states {
            hash_code = hash_code.wrapping_add(BitMixer::mix_i32(s));
            if automaton.is_accept(s) {
                is_accept = true;
            }
        }
        Self {
            nfa_states,
            transitions: None,
            hash_code,
            is_accept,
            minimal_transition: None,
            computed_transitions: 0,
            outgoing_transitions: 0,
        }
    }

    /// The hash code Lucene computes for this state; kept for parity even though the
    /// registry below is keyed by the (equivalent) NFA state array.
    fn hash_code(&self) -> i32 {
        self.hash_code
    }
}

impl Accountable for DState {
    /// Returns an estimate of the heap this determinized state occupies.
    ///
    /// Equivalent to `NFARunAutomaton.DState#ramBytesUsed`
    /// (`NFARunAutomaton.java:446-454`): a fixed, aligned shallow size — three
    /// `int` fields, one `boolean`, two whole `Transition`s (`stepTransition`
    /// and `minimalTransition`, which Java charges unconditionally), an object
    /// header and four references — plus the `nfaStates` and `transitions`
    /// arrays. A `null` `transitions` costs nothing, which is what `None` means
    /// here.
    fn ram_bytes_used(&self) -> i64 {
        RamUsageEstimator::align_object_size(
            3 * 4
                + 1
                + Transition::BYTES_USED * 2
                + RamUsageEstimator::NUM_BYTES_OBJECT_HEADER
                + RamUsageEstimator::NUM_BYTES_OBJECT_REF * 4,
        ) + RamUsageEstimator::size_of_int(&self.nfa_states)
            + self
                .transitions
                .as_ref()
                .map_or(0, |t| RamUsageEstimator::size_of_int(t))
    }
}

/// A copy of the fields of one `NFARunAutomaton.DState` (a private class in
/// Java), for the test framework's model of the Java object; see
/// [`NFARunAutomaton::d_state_views`].
#[derive(Clone, Debug)]
pub struct DStateView {
    /// `int[] nfaStates`.
    pub nfa_states: Vec<i32>,
    /// `int[] transitions`, `null` until the first transition is added.
    pub transitions: Option<Vec<i32>>,
    /// Whether `Transition minimalTransition` is non-`null`.
    pub has_minimal_transition: bool,
}

/// Mutable determinization state, kept behind a [`Mutex`] so the read-only
/// [`ByteRunnable`] and [`TransitionAccessor`] contracts can be honoured by an
/// automaton shared between enums.
#[derive(Debug, Default)]
struct Inner {
    d_state_to_ord: HashMap<(i32, Vec<i32>), i32>,
    d_states: Vec<DState>,
    /// The length of Java's `DState[] dStates`, whose slots past the last
    /// ordinal are `null`; [`ByteRunnable::size`] returns it.
    d_states_length: usize,
    /// Reusable, forked from `Operations.determinize`.
    transition_set: PointTransitionSet,
    /// Reusable.
    states_set: StateSet,
}

/// A [`RunAutomaton`](super::run_automaton::RunAutomaton) that does not require a
/// DFA.
///
/// Equivalent to `org.apache.lucene.util.automaton.NFARunAutomaton`. It lazily
/// determinizes on demand, memoizing the generated DFA states that have been
/// explored. Implemented based on <https://swtch.com/~rsc/regexp/regexp1.html>.
///
/// # Divergence from Lucene 10.6.1
///
/// Lucene states that this class is **not** thread-safe
/// (`NFARunAutomaton.java:28-31`) and fills its DFA cache (`dStateToOrd`,
/// `dStates` and the per-state transitions) from methods that are logically
/// read-only; one instance, `CompiledAutomaton.nfaRunAutomaton`, is shared by
/// every enum built from a query (`CompiledAutomaton.java:88,257,486-492`).
/// Rust forbids unsynchronised mutation of shared state, so this port guards
/// that cache — and only it — with a [`Mutex`], and
/// [`CompiledAutomaton`](super::compiled_automaton::CompiledAutomaton) shares
/// the automaton through an `Arc`. Every state an enum determinizes is the
/// one the next enum finds, as in Java; the lock is the one adaptation.
#[derive(Debug)]
pub struct NFARunAutomaton {
    /// Shared with whoever built this one, as the Java reference is.
    automaton: Arc<Automaton>,
    points: Vec<i32>,
    alphabet_size: i32,
    /// Map from char number to class.
    classmap: Vec<i32>,
    inner: Mutex<Inner>,
}

impl Clone for NFARunAutomaton {
    fn clone(&self) -> Self {
        let inner = self.inner();
        Self {
            automaton: Arc::clone(&self.automaton),
            points: self.points.clone(),
            alphabet_size: self.alphabet_size,
            classmap: self.classmap.clone(),
            inner: Mutex::new(Inner {
                d_state_to_ord: inner.d_state_to_ord.clone(),
                d_states: inner.d_states.clone(),
                d_states_length: inner.d_states_length,
                transition_set: PointTransitionSet::default(),
                states_set: StateSet::new(5),
            }),
        }
    }
}

impl PartialEq for NFARunAutomaton {
    fn eq(&self, other: &Self) -> bool {
        self.alphabet_size == other.alphabet_size && self.points == other.points
    }
}

impl Eq for NFARunAutomaton {}

impl std::hash::Hash for NFARunAutomaton {
    /// Hashes exactly the two fields [`PartialEq`] compares, so the two agree.
    ///
    /// Java's `NFARunAutomaton` overrides neither `equals` nor `hashCode`, so
    /// its Java hash is the JVM identity hash; this port already gives it
    /// value equality, and this keeps the hash consistent with it.
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.alphabet_size.hash(state);
        self.points.hash(state);
    }
}

impl NFARunAutomaton {
    /// Constructor, assuming the alphabet size is the whole Unicode code point space.
    ///
    /// The incoming automaton should be an NFA; for a DFA please use
    /// [`RunAutomaton`](super::run_automaton::RunAutomaton) for better efficiency.
    pub fn from_automaton(automaton: impl Into<Arc<Automaton>>) -> Self {
        Self::new(automaton, MAX_CODE_POINT + 1)
    }

    /// Constructor with an explicit alphabet size.
    pub fn new(automaton: impl Into<Arc<Automaton>>, alphabet_size: i32) -> Self {
        let automaton = automaton.into();
        let points = automaton.get_start_points();

        // Set alphabet table for optimal run performance.
        let mut classmap = vec![0i32; 256.min(alphabet_size).max(0) as usize];
        let mut i = 0usize;
        for (j, slot) in classmap.iter_mut().enumerate() {
            if i + 1 < points.len() && j as i32 == points[i + 1] {
                i += 1;
            }
            *slot = i as i32;
        }

        let this = Self {
            automaton,
            points,
            alphabet_size,
            classmap,
            inner: Mutex::new(Inner {
                d_state_to_ord: HashMap::new(),
                d_states: Vec::new(),
                d_states_length: INITIAL_D_STATES_LENGTH,
                transition_set: PointTransitionSet::default(),
                states_set: StateSet::new(5),
            }),
        };
        this.inner().find_d_state(Some(vec![0]), &this.automaton);
        this
    }

    /// The DFA cache, locked; a panic that poisoned the lock left the cache in a
    /// state some step completed, which the next step reads as Java would.
    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns the source automaton this NFA runs.
    pub fn automaton(&self) -> &Arc<Automaton> {
        &self.automaton
    }

    /// Returns the char interval start points (Java's private field
    /// `points`); public so that the test framework can model the Java object.
    pub fn points(&self) -> &[i32] {
        &self.points
    }

    /// Returns the map from char number to class (Java's package-private
    /// field `classmap`); public so that the test framework can model the Java
    /// object.
    pub fn classmap(&self) -> &[i32] {
        &self.classmap
    }

    /// Returns a copy of the fields of every DFA state found so far, in
    /// ordinal order (the non-`null` slots of Java's private field `dStates`,
    /// each of them also a key of `dStateToOrd`); public so that the test
    /// framework can model the Java object.
    pub fn d_state_views(&self) -> Vec<DStateView> {
        self.inner()
            .d_states
            .iter()
            .map(|state| DStateView {
                nfa_states: state.nfa_states.clone(),
                transitions: state.transitions.clone(),
                has_minimal_transition: state.minimal_transition.is_some(),
            })
            .collect()
    }

    /// Gets the character class of the given codepoint.
    pub fn get_char_class(&self, c: i32) -> i32 {
        debug_assert!(c < self.alphabet_size);

        if (c as usize) < self.classmap.len() {
            return self.classmap[c as usize];
        }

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

    /// Runs through a given codepoint array and returns whether it is accepted.
    pub fn run(&self, s: &[i32]) -> bool {
        let mut p = 0i32;
        for &c in s {
            p = ByteRunnable::step(self, p, c);
            if p == MISSING {
                return false;
            }
        }
        self.inner().d_states[p as usize].is_accept
    }

    fn set_transition_accordingly(&self, t: &mut Transition, inner: &Inner) {
        t.dest = inner.d_states[t.source as usize]
            .transitions
            .as_ref()
            .expect("INVARIANT: transitions were initialized by determinize")
            [t.transition_upto as usize];
        t.min = self.points[t.transition_upto as usize];
        if t.transition_upto == self.points.len() as i32 - 1 {
            t.max = self.alphabet_size - 1;
        } else {
            t.max = self.points[t.transition_upto as usize + 1] - 1;
        }
    }
}

impl Inner {
    /// Returns the ordinal of the given DFA state, generating a new ordinal if the
    /// given DFA state is a new one. `None` maps to [`MISSING`].
    fn find_d_state(&mut self, nfa_states: Option<Vec<i32>>, automaton: &Automaton) -> i32 {
        let Some(nfa_states) = nfa_states else {
            return MISSING;
        };
        let d_state = DState::new(nfa_states, automaton);
        let key = (d_state.hash_code(), d_state.nfa_states.clone());
        if let Some(&ord) = self.d_state_to_ord.get(&key) {
            return ord;
        }
        let ord = self.d_state_to_ord.len() as i32;
        self.d_state_to_ord.insert(key, ord);
        debug_assert!(ord as usize >= self.d_states.len());
        if ord as usize >= self.d_states_length {
            // `dStates = ArrayUtil.grow(dStates, ord + 1)`.
            self.d_states_length = ArrayUtil::oversize(
                ord as usize + 1,
                RamUsageEstimator::NUM_BYTES_OBJECT_REF as usize,
            );
        }
        self.d_states.push(d_state);
        ord
    }

    fn init_transitions(&mut self, ord: i32, num_points: usize) {
        let d = &mut self.d_states[ord as usize];
        if d.transitions.is_none() {
            d.transitions = Some(vec![NOT_COMPUTED; num_points]);
        }
    }

    fn assign_transition(&mut self, ord: i32, char_class: i32, dest: i32) {
        let d = &mut self.d_states[ord as usize];
        let transitions = d
            .transitions
            .as_mut()
            .expect("INVARIANT: init_transitions runs before assign_transition");
        if transitions[char_class as usize] == NOT_COMPUTED {
            d.computed_transitions += 1;
            transitions[char_class as usize] = dest;
            if dest != MISSING {
                d.outgoing_transitions += 1;
            }
        }
    }

    fn transition_at(&self, ord: i32, char_class: i32) -> i32 {
        self.d_states[ord as usize]
            .transitions
            .as_ref()
            .expect("INVARIANT: init_transitions runs first")[char_class as usize]
    }

    /// Given the list of NFA states of `ord` and a character `c`, computes the output
    /// list of NFA states, wrapped as a DFA state.
    ///
    /// Also records the minimal transition interval covering `c` on `ord`.
    fn step_d_state(
        &mut self,
        ord: i32,
        c: i32,
        automaton: &Automaton,
        alphabet_size: i32,
    ) -> Option<Vec<i32>> {
        self.states_set.reset();
        let mut left = -1i32;
        let mut right = alphabet_size;
        let mut step_transition = Transition::new();
        let nfa_states = self.d_states[ord as usize].nfa_states.clone();
        for nfa_state in nfa_states {
            let num_transitions = automaton.init_transition(nfa_state, &mut step_transition);
            for _ in 0..num_transitions {
                automaton.get_next_transition(&mut step_transition);
                if step_transition.min <= c && step_transition.max >= c {
                    self.states_set.incr(step_transition.dest);
                    left = step_transition.min.max(left);
                    right = step_transition.max.min(right);
                }
                if step_transition.max < c {
                    left = (step_transition.max + 1).max(left);
                }
                if step_transition.min > c {
                    right = (step_transition.min - 1).min(right);
                    // transitions in the automaton are sorted
                    break;
                }
            }
        }
        if self.states_set.size() == 0 {
            return None;
        }
        let mut minimal_transition = Transition::new();
        minimal_transition.min = left;
        minimal_transition.max = right;
        self.d_states[ord as usize].minimal_transition = Some(minimal_transition);
        Some(self.states_set.get_array().to_vec())
    }

    fn next_state(
        &mut self,
        ord: i32,
        char_class: i32,
        automaton: &Automaton,
        points: &[i32],
        alphabet_size: i32,
    ) -> i32 {
        self.init_transitions(ord, points.len());
        debug_assert!((char_class as usize) < points.len());
        if self.transition_at(ord, char_class) == NOT_COMPUTED {
            let stepped =
                self.step_d_state(ord, points[char_class as usize], automaton, alphabet_size);
            let dest = self.find_d_state(stepped, automaton);
            self.assign_transition(ord, char_class, dest);
            // we could potentially update more than one char class
            if let Some(minimal_transition) = self.d_states[ord as usize].minimal_transition.clone()
            {
                let value = self.transition_at(ord, char_class);
                // to the left
                let mut cls = char_class;
                while cls > 0 {
                    cls -= 1;
                    if points[cls as usize] < minimal_transition.min {
                        break;
                    }
                    debug_assert!(
                        self.transition_at(ord, cls) == NOT_COMPUTED
                            || self.transition_at(ord, cls) == value
                    );
                    self.assign_transition(ord, cls, value);
                }
                // to the right
                let mut cls = char_class;
                while (cls as usize) < points.len() - 1 {
                    cls += 1;
                    if points[cls as usize] > minimal_transition.max {
                        break;
                    }
                    debug_assert!(
                        self.transition_at(ord, cls) == NOT_COMPUTED
                            || self.transition_at(ord, cls) == value
                    );
                    self.assign_transition(ord, cls, value);
                }
                self.d_states[ord as usize].minimal_transition = None;
            }
        }
        self.transition_at(ord, char_class)
    }

    /// Determinizes this state only.
    ///
    /// Equivalent to the private `DState.determinize()`, for the state at
    /// `ord`: Java's inner class reaches the automaton, its points and the
    /// registry through its enclosing instance, which this port passes in.
    fn determinize_state(
        &mut self,
        ord: i32,
        automaton: &Automaton,
        points: &[i32],
        alphabet_size: i32,
    ) {
        {
            let d = &self.d_states[ord as usize];
            if let Some(transitions) = &d.transitions {
                if d.computed_transitions == transitions.len() {
                    // already determinized
                    return;
                }
            }
        }
        self.init_transitions(ord, points.len());
        // Mostly forked from Operations.determinize
        self.transition_set.reset();
        let mut step_transition = Transition::new();
        let nfa_states = self.d_states[ord as usize].nfa_states.clone();
        for nfa_state in &nfa_states {
            let num_transitions = automaton.init_transition(*nfa_state, &mut step_transition);
            for _ in 0..num_transitions {
                automaton.get_next_transition(&mut step_transition);
                self.transition_set.add(&step_transition);
            }
        }
        if self.transition_set.count == 0 {
            // no outgoing transitions
            let len = points.len();
            for cls in 0..len {
                self.force_transition(ord, cls as i32, MISSING);
            }
            self.d_states[ord as usize].computed_transitions = len;
            return;
        }

        // could use a PQ (heap) instead, since transitions for each state are sorted
        self.transition_set.sort();
        self.states_set.reset();
        let mut last_point = -1i32;
        let mut char_class = 0i32;
        for i in 0..self.transition_set.count {
            let point = self.transition_set.points[i].point;
            if self.states_set.size() > 0 {
                debug_assert!(last_point != -1);
                let values = self.states_set.get_array().to_vec();
                let dest_ord = self.find_d_state(Some(values), automaton);
                while points[char_class as usize] < last_point {
                    self.assign_transition(ord, char_class, MISSING);
                    char_class += 1;
                }
                debug_assert!(points[char_class as usize] == last_point);
                while (char_class as usize) < points.len() && points[char_class as usize] < point {
                    debug_assert!(
                        self.transition_at(ord, char_class) == NOT_COMPUTED
                            || self.transition_at(ord, char_class) == dest_ord
                    );
                    self.assign_transition(ord, char_class, dest_ord);
                    char_class += 1;
                }
                debug_assert!(
                    (char_class as usize == points.len() && point == alphabet_size)
                        || points[char_class as usize] == point
                );
            }

            // process transitions that end on this point
            // (closes an overlapping interval)
            let limit = self.transition_set.points[i].ends.next;
            let mut j = 0usize;
            while j < limit {
                let dest = self.transition_set.points[i].ends.transitions[j];
                self.states_set.decr(dest);
                j += 3;
            }
            self.transition_set.points[i].ends.next = 0;

            // process transitions that start on this point
            // (opens a new interval)
            let limit = self.transition_set.points[i].starts.next;
            let mut j = 0usize;
            while j < limit {
                let dest = self.transition_set.points[i].starts.transitions[j];
                self.states_set.incr(dest);
                j += 3;
            }

            last_point = point;
            self.transition_set.points[i].starts.next = 0;
        }
        debug_assert!(self.states_set.size() == 0);
        // it's also possible that some transitions after the charClass has
        // already been explored
        debug_assert!(self.d_states[ord as usize].computed_transitions >= char_class as usize);
        debug_assert!(
            char_class as usize == points.len()
                || self.transition_at(ord, char_class) == MISSING
                || self.transition_at(ord, char_class) == NOT_COMPUTED
        );
        // no more outgoing transitions, set the rest of the transitions to MISSING
        for cls in char_class as usize..points.len() {
            self.force_transition(ord, cls as i32, MISSING);
        }
        self.d_states[ord as usize].computed_transitions = points.len();
    }

    /// Writes a transition slot unconditionally, mirroring Lucene's
    /// `Arrays.fill(transitions, from, to, MISSING)`, which bypasses
    /// `assignTransition` and therefore leaves the counters untouched.
    fn force_transition(&mut self, ord: i32, char_class: i32, dest: i32) {
        let d = &mut self.d_states[ord as usize];
        let transitions = d
            .transitions
            .as_mut()
            .expect("INVARIANT: init_transitions runs first");
        transitions[char_class as usize] = dest;
    }
}

impl ByteRunnable for NFARunAutomaton {
    /// For a given state and an incoming codepoint, returns the next state, or
    /// `-1` if the transition does not exist.
    fn step(&self, state: i32, c: i32) -> i32 {
        let char_class = self.get_char_class(c);
        let mut inner = self.inner();
        // Java's `dStates[state] != null`: the Rust vector holds only the
        // states created so far, so a created state is one within its length.
        debug_assert!((state as usize) < inner.d_states.len());
        inner.next_state(
            state,
            char_class,
            &self.automaton,
            &self.points,
            self.alphabet_size,
        )
    }

    fn is_accept(&self, state: i32) -> bool {
        let inner = self.inner();
        debug_assert!((state as usize) < inner.d_states.len());
        inner.d_states[state as usize].is_accept
    }

    /// Returns the length of the array of DFA states, whose last slots may be
    /// unused.
    ///
    /// Equivalent to `NFARunAutomaton.getSize()`, `dStates.length`
    /// (`NFARunAutomaton.java:115-117`).
    fn size(&self) -> i32 {
        self.inner().d_states_length as i32
    }
}

impl TransitionAccessor for NFARunAutomaton {
    fn init_transition(&self, state: i32, t: &mut Transition) -> i32 {
        t.source = state;
        t.transition_upto = -1;
        self.get_num_transitions(state)
    }

    fn get_next_transition(&self, t: &mut Transition) {
        debug_assert!(t.transition_upto < self.points.len() as i32 - 1 && t.transition_upto >= -1);
        let inner = self.inner();
        loop {
            t.transition_upto += 1;
            let value = inner.transition_at(t.source, t.transition_upto);
            if value != MISSING {
                debug_assert!(value != NOT_COMPUTED);
                break;
            }
        }

        self.set_transition_accordingly(t, &inner);
    }

    fn get_num_transitions(&self, state: i32) -> i32 {
        let mut inner = self.inner();
        inner.determinize_state(state, &self.automaton, &self.points, self.alphabet_size);
        inner.d_states[state as usize].outgoing_transitions
    }

    fn get_transition(&self, state: i32, index: i32, t: &mut Transition) {
        {
            let mut inner = self.inner();
            inner.determinize_state(state, &self.automaton, &self.points, self.alphabet_size);
        }
        let inner = self.inner();
        let mut outgoing_transitions = -1i32;
        t.transition_upto = -1;
        t.source = state;
        while outgoing_transitions < index && t.transition_upto < self.points.len() as i32 - 1 {
            t.transition_upto += 1;
            if inner.transition_at(t.source, t.transition_upto) != MISSING {
                outgoing_transitions += 1;
            }
        }
        debug_assert!(outgoing_transitions == index);

        self.set_transition_accordingly(t, &inner);
    }
}

impl NFARunAutomaton {
    /// Shallow size of the Java class, the fixed part of
    /// [`NFARunAutomaton::ram_bytes_used`].
    ///
    /// Equivalent to the private `NFARunAutomaton.BASE_RAM_BYTES`, which Java
    /// computes as
    /// `RamUsageEstimator.shallowSizeOfInstance(NFARunAutomaton.class)`: an
    /// object header, the `int alphabetSize`, and the seven references
    /// `automaton`, `points`, `dStateToOrd`, `dStates`, `classmap`,
    /// `transitionSet` and `statesSet`. Measured against
    /// `lucene-core-10.5.0.jar` on a JVM with compressed references, that is 48
    /// bytes.
    const BASE_RAM_BYTES: i64 = RamUsageEstimator::align_object_size(
        RamUsageEstimator::NUM_BYTES_OBJECT_HEADER
            + 4
            + 7 * RamUsageEstimator::NUM_BYTES_OBJECT_REF,
    );
}

impl Accountable for NFARunAutomaton {
    /// Returns an estimate of the heap this NFA run automaton occupies.
    ///
    /// Equivalent to
    /// `org.apache.lucene.util.automaton.NFARunAutomaton#ramBytesUsed`
    /// (`NFARunAutomaton.java:238-245`): the shallow size of the class plus the
    /// source automaton, the `points` array, the memoized-state registry, the
    /// determinized states and the `classmap` array.
    ///
    /// The registry is charged by `RamUsageEstimator.sizeOfMap`, each entry with
    /// the whole `DState` that is its key and the boxed ordinal that is its
    /// value. `RamUsageEstimator.sizeOfObject` does not recognise a `DState[]`,
    /// so `dStates` costs
    /// [`UNKNOWN_DEFAULT_RAM_BYTES_USED`](RamUsageEstimator::UNKNOWN_DEFAULT_RAM_BYTES_USED)
    /// whatever its length.
    fn ram_bytes_used(&self) -> i64 {
        let inner = self.inner();

        // `dStates`, a `DState[]`: an array header and one reference per slot.
        let d_states = SizedObject::Unknown {
            shallow_size: RamUsageEstimator::align_object_size(
                RamUsageEstimator::NUM_BYTES_ARRAY_HEADER
                    + inner.d_states_length as i64 * RamUsageEstimator::NUM_BYTES_OBJECT_REF,
            ),
        };

        Self::BASE_RAM_BYTES
            + self.automaton.ram_bytes_used()
            + RamUsageEstimator::size_of_int(&self.points)
            + RamUsageEstimator::size_of_java_map(Some(&*inner))
            + RamUsageEstimator::size_of_object(Some(d_states))
            + RamUsageEstimator::size_of_int(&self.classmap)
    }
}

/// The registry `HashMap<DState, Integer> dStateToOrd`, as
/// `RamUsageEstimator.sizeOfMap` reads it.
impl SizedMap for Inner {
    /// `shallowSizeOfInstance(HashMap.class)`: an object header, the four
    /// references `keySet`, `values`, `table` and `entrySet`, the three `int`s
    /// `size`, `modCount` and `threshold`, and the `float` `loadFactor`.
    fn shallow_size(&self) -> i64 {
        RamUsageEstimator::align_object_size(
            RamUsageEstimator::NUM_BYTES_OBJECT_HEADER
                + 4 * RamUsageEstimator::NUM_BYTES_OBJECT_REF
                + 4 * 4,
        )
    }

    /// `shallowSizeOfInstance(HashMap.Node.class)`: an object header, the `int`
    /// `hash` and the three references `key`, `value` and `next`.
    fn entry_shallow_size(&self) -> i64 {
        RamUsageEstimator::align_object_size(
            RamUsageEstimator::NUM_BYTES_OBJECT_HEADER
                + 4
                + 3 * RamUsageEstimator::NUM_BYTES_OBJECT_REF,
        )
    }

    /// Every determinized state is a key, and its position is its value.
    fn entries(&self) -> Vec<(Option<SizedObject<'_>>, Option<SizedObject<'_>>)> {
        self.d_states
            .iter()
            .zip(0i32..)
            .map(|(state, ord)| {
                (
                    Some(SizedObject::Accountable(state)),
                    Some(SizedObject::Integer(ord)),
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod dstate_equals_tests {
    use super::*;

    /// #594: `DState.equals(Object)` is `hashCode == other.hashCode &&
    /// Arrays.equals(nfaStates, other.nfaStates)`
    /// (`NFARunAutomaton.java:437-443`): the transitions computed so far take
    /// no part.
    #[test]
    fn dstate_equals_compares_hash_code_and_nfa_states() {
        let mut automaton = Automaton::new();
        for _ in 0..3 {
            automaton.create_state();
        }
        automaton.set_accept(2, true);
        automaton.finish_state();
        let a = DState::new(vec![0, 2], &automaton);
        let mut b = DState::new(vec![0, 2], &automaton);
        b.transitions = Some(vec![1, 2, 3]);
        b.computed_transitions = 1;
        assert_eq!(a, b);
        assert_ne!(a, DState::new(vec![0, 1], &automaton));
        assert_ne!(a, DState::new(vec![0, 2, 1], &automaton));
        let mut forged = DState::new(vec![0, 2], &automaton);
        forged.hash_code = a.hash_code.wrapping_add(1);
        assert_ne!(a, forged, "a different hash code alone breaks equality");
    }
}
