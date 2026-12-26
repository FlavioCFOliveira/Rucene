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

//! Port of `org.apache.lucene.tests.search.AssertingScorer`.
//!
//! # Layout
//!
//! Java's scorer hands out two views that share its state: the
//! `FilterDocIdSetIterator` of `iterator()` and the `TwoPhaseIterator` of
//! `twoPhaseIterator()`, whose approximation is another filter. Rust's
//! [`Scorer::iterator`] and [`Scorer::two_phase_iterator`] return borrows, so
//! the views are nested fields: [`AssertingScorer`] is its own iterator view,
//! it owns the two-phase view, which owns the approximation view, which owns
//! the shared state (`Core`). Each view reaches the state through the fields
//! it owns, which is the same state Java's inner classes reach through
//! `AssertingScorer.this`.
//!
//! Java's views keep a reference to the wrapped scorer's own iterator and
//! two-phase view. [`DocIdSetIterator::doc_id`], [`DocIdSetIterator::cost`]
//! and [`TwoPhaseIterator::match_cost`] take `&self`, while a [`Scorer`]
//! lends those through `&mut self`: the wrapped scorer is held in a
//! [`RefCell`], which each of these calls borrows for its duration only.

use std::any::TypeId;
use std::cell::{Ref, RefCell};
use std::fmt;

use rucene::error::Result;
use rucene::index::index_reader::java_object_to_string_stand_in;
use rucene::index::DocAndFloatFeatureBuffer;
use rucene::search::{
    ChildScorable, DocIdSetIterator, Scorable, Scorer, TwoPhaseIterator, NO_MORE_DOCS,
};
use rucene::util::java_fmt::float_to_string;
use rucene::util::{Bits, FixedBitSet};

/// `AssertingScorer.IteratorState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IteratorState {
    /// `APPROXIMATING`.
    Approximating,
    /// `ITERATING`.
    Iterating,
    /// `SHALLOW_ADVANCING`.
    ShallowAdvancing,
    /// `FINISHED`.
    Finished,
}

impl fmt::Display for IteratorState {
    /// The Java constant name, as `assert …: state` prints it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            IteratorState::Approximating => "APPROXIMATING",
            IteratorState::Iterating => "ITERATING",
            IteratorState::ShallowAdvancing => "SHALLOW_ADVANCING",
            IteratorState::Finished => "FINISHED",
        })
    }
}

/// The fields of Java's `AssertingScorer`, shared by its views.
struct Core<'a> {
    /// `in`.
    inner: RefCell<Box<dyn Scorer + 'a>>,
    /// `canScore`.
    can_score: bool,
    /// `canSetMinCompetitiveScore`.
    can_set_min_competitive_score: bool,
    /// `state`.
    state: IteratorState,
    /// `doc`.
    doc: i32,
    /// `minCompetitiveScore`.
    min_competitive_score: f32,
    /// `lastShallowTarget`.
    last_shallow_target: i32,
}

/// The mutable fields of Java's `AssertingScorer` that a collector carries
/// from one loan of its scorer to the next (see
/// [`AssertingScorer::wrap_borrowed`]).
#[derive(Debug, Clone, Copy)]
pub(crate) struct AssertingScorerState {
    state: IteratorState,
    doc: i32,
    min_competitive_score: f32,
    last_shallow_target: i32,
}

/// A borrowed [`Scorer`] lent to an [`AssertingScorer`] for one collection
/// call: every call is forwarded.
struct BorrowedScorer<'a> {
    inner: &'a mut dyn Scorer,
}

impl Scorable for BorrowedScorer<'_> {
    fn score(&mut self) -> Result<f32> {
        self.inner.score()
    }

    fn smoothing_score(&mut self, doc_id: i32) -> Result<f32> {
        self.inner.smoothing_score(doc_id)
    }

    fn set_min_competitive_score(&mut self, min_score: f32) -> Result<()> {
        self.inner.set_min_competitive_score(min_score)
    }

    fn children(&mut self) -> Result<Vec<ChildScorable<'_>>> {
        self.inner.children()
    }

    fn as_scorer(&mut self) -> Option<&mut dyn Scorer> {
        Some(self)
    }

    fn class_id(&self) -> Option<TypeId> {
        self.inner.class_id()
    }
}

impl Scorer for BorrowedScorer<'_> {
    fn scorer_to_string(&self) -> String {
        self.inner.scorer_to_string()
    }

    fn as_indri_scorer(&mut self) -> Option<&mut dyn rucene::search::indri_scorer::IndriScorer> {
        self.inner.as_indri_scorer()
    }

    fn doc_id(&self) -> i32 {
        self.inner.doc_id()
    }

    fn iterator(&mut self) -> &mut dyn DocIdSetIterator {
        self.inner.iterator()
    }

    fn two_phase_iterator(&mut self) -> Option<&mut dyn TwoPhaseIterator> {
        self.inner.two_phase_iterator()
    }

    fn advance_shallow(&mut self, target: i32) -> Result<i32> {
        self.inner.advance_shallow(target)
    }

    fn get_max_score(&mut self, up_to: i32) -> Result<f32> {
        self.inner.get_max_score(up_to)
    }

    fn next_docs_and_scores(
        &mut self,
        up_to: i32,
        live_docs: Option<&dyn Bits>,
        buffer: &mut DocAndFloatFeatureBuffer,
    ) -> Result<()> {
        self.inner.next_docs_and_scores(up_to, live_docs, buffer)
    }
}

/// The approximation of the two-phase view: Java's anonymous
/// `FilterDocIdSetIterator` over `in.twoPhaseIterator().approximation()`.
struct AssertingApproximation<'a> {
    core: Core<'a>,
}

/// The wrapped scorer's `twoPhaseIterator()`.
fn in_two_phase<'b>(inner: &'b mut (dyn Scorer + '_)) -> &'b mut dyn TwoPhaseIterator {
    inner
        .two_phase_iterator()
        .expect("INVARIANT: the two-phase view is only handed out over a two-phase scorer")
}

impl AssertingApproximation<'_> {
    fn in_approximation(&mut self) -> &mut dyn DocIdSetIterator {
        in_two_phase(&mut **self.core.inner.get_mut()).approximation()
    }
}

impl DocIdSetIterator for AssertingApproximation<'_> {
    fn java_to_string(&self) -> String {
        java_object_to_string_stand_in("org.apache.lucene.tests.search.AssertingScorer$2")
    }

    fn doc_id(&self) -> i32 {
        in_two_phase(&mut **self.core.inner.borrow_mut())
            .approximation()
            .doc_id()
    }

    fn next_doc(&mut self) -> Result<i32> {
        java_assert!(
            self.core.state != IteratorState::Finished,
            "advance() called after NO_MORE_DOCS"
        );
        // `docID()`: the filter's `inApproximation.docID()`.
        let in_approximation_doc = self.in_approximation().doc_id();
        java_assert!(in_approximation_doc.wrapping_add(1) >= self.core.last_shallow_target);
        let next_doc = self.in_approximation().next_doc()?;
        java_assert!(
            next_doc > self.core.doc,
            "backwards advance from: {} to: {}",
            self.core.doc,
            next_doc
        );
        self.core.state = if next_doc == NO_MORE_DOCS {
            IteratorState::Finished
        } else {
            IteratorState::Approximating
        };
        java_assert!(self.in_approximation().doc_id() == next_doc);
        self.core.doc = next_doc;
        Ok(next_doc)
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        java_assert!(
            self.core.state != IteratorState::Finished,
            "advance() called after NO_MORE_DOCS"
        );
        java_assert!(
            target > self.core.doc,
            "target must be > docID(), got {} <= {}",
            target,
            self.core.doc
        );
        java_assert!(target >= self.core.last_shallow_target);
        let advanced = self.in_approximation().advance(target)?;
        java_assert!(
            advanced >= target,
            "backwards advance from: {} to: {}",
            target,
            advanced
        );
        self.core.state = if advanced == NO_MORE_DOCS {
            IteratorState::Finished
        } else {
            IteratorState::Approximating
        };
        java_assert!(self.in_approximation().doc_id() == advanced);
        self.core.doc = advanced;
        Ok(advanced)
    }

    fn cost(&self) -> i64 {
        in_two_phase(&mut **self.core.inner.borrow_mut())
            .approximation()
            .cost()
    }
}

/// Java's anonymous `TwoPhaseIterator` of `twoPhaseIterator()`.
struct AssertingTwoPhase<'a> {
    approximation: AssertingApproximation<'a>,
}

impl TwoPhaseIterator for AssertingTwoPhase<'_> {
    /// `"AssertingScorer@asTwoPhaseIterator(" + in + ")"`.
    fn two_phase_to_string(&self) -> String {
        format!(
            "AssertingScorer@asTwoPhaseIterator({})",
            in_two_phase(&mut **self.approximation.core.inner.borrow_mut()).two_phase_to_string()
        )
    }

    fn approximation(&mut self) -> &mut dyn DocIdSetIterator {
        &mut self.approximation
    }

    fn approximation_ref(&self) -> &dyn DocIdSetIterator {
        &self.approximation
    }

    fn matches(&mut self) -> Result<bool> {
        let state = self.approximation.core.state;
        java_assert!(state == IteratorState::Approximating, "{state}");
        let matches = in_two_phase(&mut **self.approximation.core.inner.get_mut()).matches()?;
        if matches {
            let in_approximation_doc = self.approximation.in_approximation().doc_id();
            java_assert!(
                self.approximation.core.inner.get_mut().iterator().doc_id() == in_approximation_doc,
                "Approximation and scorer don't advance synchronously"
            );
            self.approximation.core.doc = in_approximation_doc;
            self.approximation.core.state = IteratorState::Iterating;
        }
        Ok(matches)
    }

    fn match_cost(&self) -> f32 {
        let match_cost =
            in_two_phase(&mut **self.approximation.core.inner.borrow_mut()).match_cost();
        java_assert_unchecked!(!match_cost.is_nan());
        java_assert_unchecked!(match_cost >= 0.0);
        match_cost
    }
}

impl fmt::Debug for AssertingTwoPhase<'_> {
    /// `"AssertingScorer@asTwoPhaseIterator(" + in + ")"`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.two_phase_to_string())
    }
}

/// Wraps a [`Scorer`] with additional checks: the state machine of its
/// iterator and two-phase views, the order of `advanceShallow` targets, the
/// minimum competitive score and the scores themselves.
///
/// Equivalent to `org.apache.lucene.tests.search.AssertingScorer`. The scorer
/// is its own iterator view (`iterator()`, Java's `FilterDocIdSetIterator`);
/// see the module documentation for the layout.
pub struct AssertingScorer<'a> {
    two_phase: AssertingTwoPhase<'a>,
}

impl fmt::Debug for AssertingScorer<'_> {
    /// `"AssertingScorer(" + in + ")"`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.scorer_to_string())
    }
}

impl<'a> AssertingScorer<'a> {
    /// `AssertingScorer.wrap(other, canScore, canSetMinCompetitiveScore)`.
    ///
    /// Java's `wrap(null, …)` returns `null`; a caller holding an
    /// `Option<Box<dyn Scorer>>` maps it.
    pub fn wrap(
        other: Box<dyn Scorer + 'a>,
        can_score: bool,
        can_set_min_competitive_score: bool,
    ) -> Box<dyn Scorer + 'a> {
        Box::new(Self::new(other, can_score, can_set_min_competitive_score))
    }

    /// The private constructor: `doc` starts at `in.docID()`.
    fn new(
        inner: Box<dyn Scorer + 'a>,
        can_score: bool,
        can_set_min_competitive_score: bool,
    ) -> AssertingScorer<'a> {
        let doc = inner.doc_id();
        AssertingScorer {
            two_phase: AssertingTwoPhase {
                approximation: AssertingApproximation {
                    core: Core {
                        inner: RefCell::new(inner),
                        can_score,
                        can_set_min_competitive_score,
                        state: IteratorState::Iterating,
                        doc,
                        min_competitive_score: 0.0,
                        last_shallow_target: -1,
                    },
                },
            },
        }
    }

    fn core(&self) -> &Core<'a> {
        &self.two_phase.approximation.core
    }

    fn core_mut(&mut self) -> &mut Core<'a> {
        &mut self.two_phase.approximation.core
    }

    /// Wraps a borrowed scorer with the state machine `state` carries over
    /// from an earlier wrapper of the same scorer.
    ///
    /// Java's `AssertingLeafCollector.setScorer` builds one
    /// `AssertingScorer.wrap(scorer, true, true)` that the wrapped collector
    /// keeps; this port lends the scorer to every collection call, so the
    /// collector keeps the wrapper's state ([`AssertingScorerState`]) and
    /// rebuilds the wrapper around each loan.
    pub(crate) fn wrap_borrowed(
        other: &'a mut dyn Scorer,
        state: Option<AssertingScorerState>,
    ) -> AssertingScorer<'a> {
        let mut scorer = Self::new(Box::new(BorrowedScorer { inner: other }), true, true);
        if let Some(state) = state {
            let core = scorer.core_mut();
            core.state = state.state;
            core.doc = state.doc;
            core.min_competitive_score = state.min_competitive_score;
            core.last_shallow_target = state.last_shallow_target;
        }
        scorer
    }

    /// The state machine of this wrapper (see
    /// [`wrap_borrowed`](Self::wrap_borrowed)).
    pub(crate) fn state_snapshot(&self) -> AssertingScorerState {
        let core = self.core();
        AssertingScorerState {
            state: core.state,
            doc: core.doc,
            min_competitive_score: core.min_competitive_score,
            last_shallow_target: core.last_shallow_target,
        }
    }

    /// `getIn()`.
    pub fn get_in(&self) -> Ref<'_, dyn Scorer + 'a> {
        Ref::map(self.core().inner.borrow(), |inner| &**inner)
    }

    /// The current state of the iterator views (Java's package-private
    /// `state` field).
    pub fn state(&self) -> IteratorState {
        self.core().state
    }

    /// `iterating()`: whether the scorer is positioned on a document it
    /// iterated to. The state cannot be required to be `ITERATING` alone,
    /// because of caching scorer wrappers.
    fn iterating(&self) -> bool {
        match Scorer::doc_id(self) {
            -1 | NO_MORE_DOCS => false,
            _ => self.core().state == IteratorState::Iterating,
        }
    }
}

impl Scorable for AssertingScorer<'_> {
    fn score(&mut self) -> Result<f32> {
        java_assert!(self.core().can_score);
        let state = self.core().state;
        java_assert!(self.iterating(), "{state}");
        let score = self.core_mut().inner.get_mut().score()?;
        java_assert!(
            !score.is_nan(),
            "NaN score for in={}",
            self.core().inner.borrow().scorer_to_string()
        );
        if cfg!(debug_assertions) && self.core().last_shallow_target != -1 {
            let doc = Scorer::doc_id(self);
            let max_score = self.get_max_score(doc)?;
            let within = score <= max_score;
            java_assert!(within);
        }
        // `Float.compare(score, 0f) >= 0`: -0f compares below 0f.
        java_assert!(
            rucene::util::java_float_compare(score, 0.0) != std::cmp::Ordering::Less,
            "{}",
            float_to_string(score)
        );
        Ok(score)
    }

    fn set_min_competitive_score(&mut self, score: f32) -> Result<()> {
        java_assert!(self.core().can_score);
        java_assert!(self.core().can_set_min_competitive_score);
        java_assert!(!score.is_nan());
        let not_decreasing = score >= self.core().min_competitive_score;
        java_assert!(not_decreasing);
        self.core_mut()
            .inner
            .get_mut()
            .set_min_competitive_score(score)?;
        self.core_mut().min_competitive_score = score;
        Ok(())
    }

    fn children(&mut self) -> Result<Vec<ChildScorable<'_>>> {
        // We cannot hide that we hold a single child, else collectors (e.g.
        // ToParentBlockJoinCollector) that need to walk the scorer tree will
        // miss/skip the Scorer we wrap.
        Ok(vec![ChildScorable::new(
            &mut **self.core_mut().inner.get_mut(),
            "SHOULD",
        )])
    }

    /// An `AssertingScorer` is a `Scorer` (`instanceof Scorer`).
    fn as_scorer(&mut self) -> Option<&mut dyn Scorer> {
        Some(self)
    }

    /// `instanceof AssertingScorer` (see [`Scorable::class_id`]).
    fn class_id(&self) -> Option<TypeId> {
        Some(TypeId::of::<AssertingScorer<'static>>())
    }
}

impl Scorer for AssertingScorer<'_> {
    /// `"AssertingScorer(" + in + ")"`.
    fn scorer_to_string(&self) -> String {
        format!(
            "AssertingScorer({})",
            self.core().inner.borrow().scorer_to_string()
        )
    }

    fn doc_id(&self) -> i32 {
        self.core().inner.borrow().doc_id()
    }

    fn iterator(&mut self) -> &mut dyn DocIdSetIterator {
        self
    }

    fn two_phase_iterator(&mut self) -> Option<&mut dyn TwoPhaseIterator> {
        let core = &mut self.two_phase.approximation.core;
        let in_approximation_doc = core
            .inner
            .get_mut()
            .two_phase_iterator()?
            .approximation()
            .doc_id();
        java_assert_unchecked!(in_approximation_doc == core.doc);
        Some(&mut self.two_phase)
    }

    fn advance_shallow(&mut self, target: i32) -> Result<i32> {
        java_assert!(self.core().can_score);
        let last_shallow_target = self.core().last_shallow_target;
        java_assert!(
            target >= last_shallow_target,
            "called on decreasing targets: target = {} < last target = {}",
            target,
            last_shallow_target
        );
        let doc_id = Scorer::doc_id(self);
        java_assert!(target >= doc_id, "target = {} < docID = {}", target, doc_id);
        let up_to = self.core_mut().inner.get_mut().advance_shallow(target)?;
        java_assert!(up_to >= target, "upTo = {} < target = {}", up_to, target);
        let core = self.core_mut();
        core.last_shallow_target = target;
        if target != core.doc {
            core.state = IteratorState::ShallowAdvancing;
        }
        Ok(up_to)
    }

    fn get_max_score(&mut self, up_to: i32) -> Result<f32> {
        java_assert!(self.core().can_score);
        let last_shallow_target = self.core().last_shallow_target;
        java_assert!(
            up_to >= last_shallow_target,
            "uTo = {} < last target = {}",
            up_to,
            last_shallow_target
        );
        java_assert!(
            Scorer::doc_id(self) >= 0 || last_shallow_target >= 0,
            "Cannot get max scores until the iterator is positioned or advanceShallow has been called"
        );
        self.core_mut().inner.get_mut().get_max_score(up_to)
    }

    fn next_docs_and_scores(
        &mut self,
        up_to: i32,
        live_docs: Option<&dyn Bits>,
        buffer: &mut DocAndFloatFeatureBuffer,
    ) -> Result<()> {
        java_assert!(self.core().doc != -1);
        let core = self.core_mut();
        let inner = core.inner.get_mut();
        inner.next_docs_and_scores(up_to, live_docs, buffer)?;
        let in_doc = inner.iterator().doc_id();
        if core.doc != in_doc {
            core.doc = in_doc;
            core.state = if in_doc == NO_MORE_DOCS {
                IteratorState::Finished
            } else {
                IteratorState::Iterating
            };
        }
        java_assert!(
            buffer.size != 0 || core.doc >= up_to,
            "An empty buffer means that no doc is left before upTo={up_to}, but the iterator is on \
             doc={}. Implementations that filter the buffer, e.g. on liveDocs, must keep loading \
             batches until one is non-empty.",
            core.doc
        );
        Ok(())
    }
}

/// The iterator view: Java's anonymous `FilterDocIdSetIterator` of
/// `iterator()`.
impl DocIdSetIterator for AssertingScorer<'_> {
    fn java_to_string(&self) -> String {
        java_object_to_string_stand_in("org.apache.lucene.tests.search.AssertingScorer$1")
    }

    fn doc_id(&self) -> i32 {
        let mut inner = self.core().inner.borrow_mut();
        let in_doc = inner.iterator().doc_id();
        java_assert_unchecked!(inner.doc_id() == in_doc);
        in_doc
    }

    fn next_doc(&mut self) -> Result<i32> {
        java_assert!(
            self.core().state != IteratorState::Finished,
            "nextDoc() called after NO_MORE_DOCS"
        );
        let in_doc = self.checked_doc_id()?;
        java_assert!(in_doc.wrapping_add(1) >= self.core().last_shallow_target);
        let core = self.core_mut();
        let inner = core.inner.get_mut();
        let next_doc = inner.iterator().next_doc()?;
        java_assert!(
            next_doc > core.doc,
            "backwards nextDoc from {} to {} {}",
            core.doc,
            next_doc,
            inner.iterator().java_to_string()
        );
        core.state = if next_doc == NO_MORE_DOCS {
            IteratorState::Finished
        } else {
            IteratorState::Iterating
        };
        let in_doc = inner.iterator().doc_id();
        java_assert!(in_doc == next_doc);
        java_assert!(inner.doc_id() == in_doc);
        core.doc = next_doc;
        Ok(next_doc)
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        let core = self.core_mut();
        java_assert!(
            core.state != IteratorState::Finished,
            "advance() called after NO_MORE_DOCS"
        );
        java_assert!(
            target > core.doc,
            "target must be > docID(), got {} <= {}",
            target,
            core.doc
        );
        java_assert!(target >= core.last_shallow_target);
        let inner = core.inner.get_mut();
        let advanced = inner.iterator().advance(target)?;
        java_assert!(
            advanced >= target,
            "backwards advance from: {} to: {}",
            target,
            advanced
        );
        core.state = if advanced == NO_MORE_DOCS {
            IteratorState::Finished
        } else {
            IteratorState::Iterating
        };
        let in_doc = inner.iterator().doc_id();
        java_assert!(
            in_doc == advanced,
            "{} != {} in {}",
            in_doc,
            advanced,
            inner.iterator().java_to_string()
        );
        java_assert!(inner.doc_id() == in_doc);
        core.doc = advanced;
        Ok(advanced)
    }

    fn cost(&self) -> i64 {
        self.core().inner.borrow_mut().iterator().cost()
    }

    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        if cfg!(debug_assertions) {
            let doc_id = self.checked_doc_id()?;
            java_assert!(doc_id != -1);
            let doc_id = self.checked_doc_id()?;
            java_assert!(offset <= doc_id);
        }
        self.core_mut()
            .inner
            .get_mut()
            .iterator()
            .into_bit_set(up_to, bit_set, offset)?;
        if cfg!(debug_assertions) {
            let doc_id = self.checked_doc_id()?;
            java_assert!(doc_id >= up_to);
        }
        Ok(())
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        java_assert!(self.core().state == IteratorState::Iterating);
        let next_non_matching_doc_id = self
            .core_mut()
            .inner
            .get_mut()
            .iterator()
            .doc_id_run_end()?;
        if cfg!(debug_assertions) {
            let doc_id = self.checked_doc_id()?;
            java_assert!(next_non_matching_doc_id > doc_id);
        }
        Ok(next_non_matching_doc_id)
    }
}

impl AssertingScorer<'_> {
    /// The iterator view's `docID()` as Java's filter runs it from its own
    /// methods: `assert AssertingScorer.this.in.docID() == in.docID();
    /// return in.docID();`.
    fn checked_doc_id(&mut self) -> Result<i32> {
        let inner = self.core_mut().inner.get_mut();
        let in_doc = inner.iterator().doc_id();
        java_assert!(inner.doc_id() == in_doc);
        Ok(in_doc)
    }
}

#[cfg(test)]
mod tests {
    use rucene::search::doc_id_set_iterator::range;
    use rucene::search::{ConstantScoreScorer, ScoreMode};

    use super::*;

    /// Java's iterator view returns `in.docIDRunEnd()`: the run end of a
    /// range iterator is its end, not `docID() + 1`.
    #[test]
    fn doc_id_run_end_is_the_wrapped_iterators() {
        let inner = ConstantScoreScorer::from_iterator(
            1.0,
            ScoreMode::COMPLETE,
            Box::new(range(0, 10).expect("a valid range")),
        );
        let mut scorer = AssertingScorer::wrap(Box::new(inner), true, false);
        assert_eq!(scorer.iterator().next_doc().expect("nextDoc"), 0);
        assert_eq!(scorer.iterator().doc_id_run_end().expect("docIDRunEnd"), 10);
    }
}
