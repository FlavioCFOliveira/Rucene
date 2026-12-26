//! Scoring phrase matches, ported from
//! `org.apache.lucene.search.PhraseScorer`.

#![deny(unsafe_code)]

use crate::error::Result;
use crate::index::NumericDocValues;
use crate::search::collection_terminated_exception::CollectionResult;
use crate::search::collector::LeafCollector;
use crate::search::doc_id_set_iterator::{DocIdSetIterator, NO_MORE_DOCS};
use crate::search::exact_phrase_matcher::ExactPhraseMatcher;
use crate::search::phrase_matcher::{PhraseMatcher, PhraseScoring};
use crate::search::scorable::Scorable;
use crate::search::score_mode::ScoreMode;
use crate::search::scorer::Scorer;
use crate::search::sim_scorer_source::SharedSimScorer;
use crate::search::sloppy_phrase_matcher::SloppyPhraseMatcher;
use crate::search::two_phase_iterator::TwoPhaseIterator;
use crate::util::{Bits, FixedBitSet};

/// The matcher of a [`PhraseScorer`].
///
/// PERF: Java's JIT inlines the matcher it sees in the loop over the
/// candidates; here the two matchers of the port are held by their concrete
/// type, and reached with static calls.
enum Matcher {
    Exact(Box<ExactPhraseMatcher>),
    Sloppy(Box<SloppyPhraseMatcher>),
    Other(Box<dyn PhraseMatcher>),
}

/// Calls `$body` with `$m` bound to the matcher, by its concrete type when that
/// is known.
macro_rules! with_matcher {
    ($matcher:expr, $m:ident => $body:expr) => {
        match $matcher {
            Matcher::Exact($m) => $body,
            Matcher::Sloppy($m) => $body,
            Matcher::Other($m) => $body,
        }
    };
}

impl Matcher {
    fn new(matcher: Box<dyn PhraseMatcher>) -> Self {
        if !matcher.has_any() {
            return Self::Other(matcher);
        }
        let any = matcher
            .into_any()
            .expect("INVARIANT: has_any answered for this matcher");
        match any.downcast::<ExactPhraseMatcher>() {
            Ok(exact) => Self::Exact(exact),
            Err(any) => Self::Sloppy(
                any.downcast()
                    .expect("INVARIANT: only the two matchers of the port answer has_any"),
            ),
        }
    }
}

/// A [`Scorer`] over the matches of a [`PhraseMatcher`].
///
/// Equivalent to the package-private
/// `org.apache.lucene.search.PhraseScorer`; it is public here because Rust has
/// no package visibility and [`PhraseWeight`](crate::search::PhraseWeight)
/// lives in a sibling module.
pub struct PhraseScorer {
    /// The matcher, which owns the approximation, the impacts-aware
    /// approximation and the score cache Java keeps as three aliasing fields
    /// beside it.
    matcher: Matcher,
    score_mode: ScoreMode,
    /// Java's `simScorer`, `norms` and `minCompetitiveScore` fields.
    scoring: PhraseScoring,
    match_cost: f32,
    freq: f32,
}

impl std::fmt::Debug for PhraseScorer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhraseScorer")
            .field("score_mode", &self.score_mode)
            .field("match_cost", &self.match_cost)
            .finish_non_exhaustive()
    }
}

impl PhraseScorer {
    /// Returns the matcher of this scorer.
    ///
    /// Equivalent to the package-private field `PhraseScorer.matcher`
    /// (`PhraseScorer.java:29`), which Java tests read; public because Rust
    /// has no package-private visibility.
    pub fn matcher(&mut self) -> &mut dyn PhraseMatcher {
        with_matcher!(&mut self.matcher, m => &mut **m)
    }

    /// Creates a scorer over the given matcher.
    ///
    /// Equivalent to
    /// `PhraseScorer(PhraseMatcher, ScoreMode, SimScorer, NumericDocValues)`.
    pub fn new(
        matcher: Box<dyn PhraseMatcher>,
        score_mode: ScoreMode,
        sim_scorer: SharedSimScorer,
        norms: Option<Box<dyn NumericDocValues>>,
    ) -> Self {
        let match_cost = matcher.get_match_cost();
        Self {
            matcher: Matcher::new(matcher),
            score_mode,
            scoring: PhraseScoring::new(sim_scorer, norms),
            match_cost,
            freq: 0.0,
        }
    }

    /// The body of [`Scorer::score_two_phase`].
    fn score_candidates(
        &mut self,
        collector: &mut dyn LeafCollector,
        accept_docs: Option<&dyn Bits>,
        max: i32,
    ) -> CollectionResult<()> {
        let mut doc = DocIdSetIterator::doc_id(self);
        while doc < max {
            if accept_docs.is_none_or(|bits| bits.get(doc as usize)) && self.matches_inlined()? {
                collector.collect(doc, self)?;
            }
            doc = self.next_candidate()?;
        }
        Ok(())
    }

    /// The next document of the approximation, compiled into the loops over it.
    #[inline(always)]
    fn next_candidate(&mut self) -> Result<i32> {
        with_matcher!(&mut self.matcher, m => m.next_approximation_doc())
    }

    /// The body of [`TwoPhaseIterator::matches`].
    #[inline(always)]
    fn matches_inlined(&mut self) -> Result<bool> {
        let competitive =
            self.score_mode == ScoreMode::TOP_SCORES && self.scoring.min_competitive_score > 0.0;
        // `score` reads it only on a document that matches.
        self.freq = 0.0;
        with_matcher!(&mut self.matcher, m => m.matches(competitive.then_some(&mut self.scoring)))
    }

    /// Confirms the candidates of the approximation, which is what
    /// `TwoPhaseIterator.asDocIdSetIterator(twoPhaseIterator())` does for
    /// Java's `iterator()`.
    fn confirm(&mut self, mut doc: i32) -> Result<i32> {
        loop {
            if doc == NO_MORE_DOCS {
                return Ok(NO_MORE_DOCS);
            }
            if TwoPhaseIterator::matches(self)? {
                return Ok(doc);
            }
            doc = with_matcher!(&mut self.matcher, m => m.next_approximation_doc())?;
        }
    }
}

impl DocIdSetIterator for PhraseScorer {
    /// Java's `iterator()` is the view `TwoPhaseIterator.asDocIdSetIterator`
    /// returns.
    fn wraps_two_phase_iterator(&self) -> bool {
        true
    }

    fn doc_id(&self) -> i32 {
        with_matcher!(&self.matcher, m => m.doc_id())
    }

    fn next_doc(&mut self) -> Result<i32> {
        let doc = with_matcher!(&mut self.matcher, m => m.next_approximation_doc())?;
        self.confirm(doc)
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        let doc = with_matcher!(&mut self.matcher, m => m.advance_approximation(target))?;
        self.confirm(doc)
    }

    fn cost(&self) -> i64 {
        with_matcher!(&self.matcher, m => m.approximation_ref()).cost()
    }
}

impl TwoPhaseIterator for PhraseScorer {
    fn approximation(&mut self) -> &mut dyn DocIdSetIterator {
        with_matcher!(&mut self.matcher, m => m.approximation())
    }

    fn approximation_ref(&self) -> &dyn DocIdSetIterator {
        with_matcher!(&self.matcher, m => m.approximation_ref())
    }

    fn next_approximation_doc(&mut self) -> Result<i32> {
        self.next_candidate()
    }

    fn advance_approximation(&mut self, target: i32) -> Result<i32> {
        with_matcher!(&mut self.matcher, m => m.advance_approximation(target))
    }

    fn matches(&mut self) -> Result<bool> {
        self.matches_inlined()
    }

    fn match_cost(&self) -> f32 {
        self.match_cost
    }

    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        if self.score_mode != ScoreMode::TOP_SCORES {
            // The walk below, compiled for the matcher.
            if with_matcher!(&self.matcher, m => m.doc_id()) < up_to {
                self.freq = 0.0;
            }
            return with_matcher!(&mut self.matcher, m => m.into_bit_set(up_to, bit_set, offset));
        }
        let mut doc = with_matcher!(&self.matcher, m => m.doc_id());
        while doc < up_to {
            if TwoPhaseIterator::matches(self)? {
                bit_set.set((doc - offset) as usize);
            }
            doc = with_matcher!(&mut self.matcher, m => m.next_approximation_doc())?;
        }
        Ok(())
    }
}

impl Scorable for PhraseScorer {
    /// This scorer answers with itself: Java's `instanceof` and
    /// `getClass()` on a `Scorable` see the `PhraseScorer`.
    fn as_scorer(&mut self) -> Option<&mut dyn crate::search::Scorer> {
        Some(self)
    }

    fn score(&mut self) -> Result<f32> {
        if self.freq == 0.0 {
            self.freq = with_matcher!(&mut self.matcher, m => m.sum_sloppy_weights())?;
        }
        self.scoring
            .score(self.freq, with_matcher!(&self.matcher, m => m.doc_id()))
    }

    fn set_min_competitive_score(&mut self, min_score: f32) -> Result<()> {
        self.scoring.min_competitive_score = min_score;
        with_matcher!(&mut self.matcher, m => m.set_min_competitive_score(min_score));
        Ok(())
    }
}

impl Scorer for PhraseScorer {
    fn scorer_to_string(&self) -> String {
        crate::index::index_reader::java_object_to_string_stand_in(
            "org.apache.lucene.search.PhraseScorer",
        )
    }

    /// This scorer answers with itself: Java tests `instanceof PhraseScorer`.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    /// This scorer answers with itself: Java casts to `PhraseScorer`.
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }

    fn doc_id(&self) -> i32 {
        with_matcher!(&self.matcher, m => m.doc_id())
    }

    fn score_two_phase(
        &mut self,
        collector: &mut dyn LeafCollector,
        accept_docs: Option<&dyn Bits>,
        max: i32,
    ) -> Option<CollectionResult<()>> {
        Some(self.score_candidates(collector, accept_docs, max))
    }

    fn iterator(&mut self) -> &mut dyn DocIdSetIterator {
        self
    }

    fn two_phase_iterator(&mut self) -> Option<&mut dyn TwoPhaseIterator> {
        Some(self)
    }

    fn advance_shallow(&mut self, target: i32) -> Result<i32> {
        with_matcher!(&mut self.matcher, m => m.advance_shallow(target))
    }

    fn get_max_score(&mut self, up_to: i32) -> Result<f32> {
        with_matcher!(&mut self.matcher, m => m.get_max_score(up_to))
    }
}
