//! Required-except-prohibited bulk scoring, ported from
//! `org.apache.lucene.search.ReqExclBulkScorer`.

#![deny(unsafe_code)]

use crate::error::Result;
use crate::search::bulk_scorer::BulkScorer;
use crate::search::collection_terminated_exception::CollectionResult;
use crate::search::collector::LeafCollector;
use crate::search::conjunction_disi::ConjunctionMember;
use crate::search::doc_id_set_iterator::DocIdSetIterator;
use crate::search::scorer::Scorer;
use crate::search::two_phase_iterator::TwoPhaseIterator;
use crate::util::{Bits, FixedBitSet};

/// The size of the windows the exclusion is loaded over.
///
/// Equivalent to the private `ReqExclBulkScorer.WINDOW_SIZE`.
const WINDOW_SIZE: i32 = 4096;

/// A [`BulkScorer`] that removes the matches of a prohibited clause from those
/// of a required one.
///
/// Equivalent to the `final class
/// org.apache.lucene.search.ReqExclBulkScorer`. Each window of 4,096 documents
/// loads the prohibited clause into a bit set, inverts it, combines it with the
/// accepted documents, and hands the result to the required clause as its
/// accept docs.
///
/// **Divergence from Lucene 10.5.0.** Java's three constructors store the
/// prohibited clause as an approximation plus an optional two-phase view — the
/// same pair a [`ConjunctionMember`] holds — so this port keeps it in one, which
/// is also what lets the scorer, iterator and two-phase forms share the code.
pub struct ReqExclBulkScorer {
    req: Box<dyn BulkScorer>,
    excl: ConjunctionMember,
    window_bits: WindowBits,
}

impl std::fmt::Debug for ReqExclBulkScorer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReqExclBulkScorer").finish_non_exhaustive()
    }
}

impl ReqExclBulkScorer {
    /// Removes the matches of a prohibited [`Scorer`].
    ///
    /// Equivalent to `ReqExclBulkScorer(BulkScorer, Scorer)`.
    pub fn from_scorer(req: Box<dyn BulkScorer>, excl: Box<dyn Scorer>) -> Self {
        Self {
            req,
            excl: ConjunctionMember::from_scorer(excl),
            window_bits: WindowBits::new(),
        }
    }

    /// Removes the matches of a prohibited [`DocIdSetIterator`].
    ///
    /// Equivalent to `ReqExclBulkScorer(BulkScorer, DocIdSetIterator)`.
    pub fn from_iterator(req: Box<dyn BulkScorer>, excl: Box<dyn DocIdSetIterator>) -> Self {
        Self {
            req,
            excl: ConjunctionMember::from_iterator(excl),
            window_bits: WindowBits::new(),
        }
    }

    /// Removes the matches of a prohibited [`TwoPhaseIterator`].
    ///
    /// Equivalent to `ReqExclBulkScorer(BulkScorer, TwoPhaseIterator)`.
    pub fn from_two_phase(req: Box<dyn BulkScorer>, excl: Box<dyn TwoPhaseIterator>) -> Self {
        Self {
            req,
            excl: ConjunctionMember::from_two_phase(excl),
            window_bits: WindowBits::new(),
        }
    }
}

/// The documents of the current window that the prohibited clause does not
/// match and the caller accepts, as the accept docs of the required clause.
///
/// Equivalent to the package-private `ReqExclBulkScorer.WindowBits`.
#[doc(hidden)]
#[derive(Debug)]
pub struct WindowBits {
    /// Bit `i` stands for the document `window_base + i`.
    pub window_mask: FixedBitSet,
    window_base: i32,
    window_end: i32,
    length: i32,
}

impl WindowBits {
    /// Creates bits over an empty window.
    pub fn new() -> Self {
        Self {
            window_mask: FixedBitSet::new(WINDOW_SIZE as usize),
            window_base: 0,
            window_end: 0,
            length: 0,
        }
    }

    /// Moves these bits to the window `[window_base, window_end)`.
    ///
    /// Equivalent to `WindowBits.reset(int, int, int)`.
    pub fn reset(&mut self, window_base: i32, window_end: i32, length: i32) {
        self.window_base = window_base;
        self.window_end = window_end;
        self.length = length;
    }
}

impl Default for WindowBits {
    fn default() -> Self {
        Self::new()
    }
}

impl Bits for WindowBits {
    fn get(&self, index: usize) -> bool {
        debug_assert!(index >= self.window_base as usize && index < self.window_end as usize);
        self.window_mask.get(index - self.window_base as usize)
    }

    fn length(&self) -> usize {
        self.length as usize
    }

    fn apply_mask(&self, bit_set: &mut FixedBitSet, offset: usize) -> Result<()> {
        let length = bit_set.length();
        let offset = offset as i32;
        // Java's `Math.min(NO_MORE_DOCS, offset + bitSet.length())`: the `int`
        // addition wraps, so the minimum never applies.
        let bit_set_end = offset.wrapping_add(length as i32);
        // The absolute doc ID ranges for `bit_set` and the current window.
        let from = self.window_base.max(offset);
        let to = self.window_end.min(bit_set_end);
        if from >= to {
            bit_set.clear_all();
            return Ok(());
        }

        let target_from = (from - offset) as usize;
        if target_from > 0 {
            bit_set.clear_range(0, target_from);
        }

        let target_to = (to - offset) as usize;
        if target_to < length {
            bit_set.clear_range(target_to, length);
        }

        FixedBitSet::and_range(
            &self.window_mask,
            (from - self.window_base) as usize,
            bit_set,
            target_from,
            (to - from) as usize,
        );
        Ok(())
    }
}

impl BulkScorer for ReqExclBulkScorer {
    /// This bulk scorer answers with itself: Java tests `instanceof ReqExclBulkScorer`.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn score(
        &mut self,
        collector: &mut dyn LeafCollector,
        accept_docs: Option<&dyn Bits>,
        min: i32,
        max: i32,
    ) -> CollectionResult<i32> {
        let Self {
            req,
            excl,
            window_bits,
        } = self;

        let mut up_to = min;

        while up_to < max {
            let window_min = up_to;
            let window_max =
                i64::from(max).min(i64::from(window_min) + i64::from(WINDOW_SIZE)) as i32;

            if excl.doc_id() < window_min {
                excl.advance(window_min)?;
            }

            let window_mask = &mut window_bits.window_mask;
            window_mask.clear_all();
            excl.into_bit_set(window_max, window_mask, window_min)?;
            let window_length = window_max - window_min;
            let valid_window_length = match accept_docs {
                None => window_length,
                Some(accept_docs) => window_length
                    .min(accept_docs.length() as i32 - window_min)
                    .max(0),
            };
            window_mask.flip_range(0, valid_window_length as usize);
            if valid_window_length < window_length {
                window_mask.clear_range(valid_window_length as usize, window_length as usize);
            }
            if let Some(accept_docs) = accept_docs {
                accept_docs.apply_mask(window_mask, window_min as usize)?;
            }
            window_bits.reset(
                window_min,
                window_max,
                accept_docs.map_or(max, |accept_docs| accept_docs.length() as i32),
            );
            up_to = req.score(collector, Some(&*window_bits), window_min, window_max)?;
        }

        if up_to == max {
            up_to = req.score(collector, accept_docs, max, max)?;
        }
        Ok(up_to)
    }

    fn cost(&self) -> i64 {
        self.req.cost()
    }
}
