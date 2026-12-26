//! MAXSCORE bulk scoring, ported from
//! `org.apache.lucene.search.MaxScoreBulkScorer`.

#![deny(unsafe_code)]

use crate::error::Result;
use crate::index::DocAndFloatFeatureBuffer;
use crate::search::bulk_scorer::BulkScorer;
use crate::search::collection_terminated_exception::CollectionResult;
use crate::search::collector::LeafCollector;
use crate::search::disi_priority_queue::DisiPriorityQueue;
use crate::search::disi_wrapper::DisiWrapper;
use crate::search::doc_id_set_iterator::NO_MORE_DOCS;
use crate::search::scorable::SimpleScorable;
use crate::search::scorer::Scorer;
use crate::search::scorer_util::{DocAndScoreAccBuffer, ScorerUtil};
use crate::search::term_scorer::TermScorer;
use crate::util::java_math;
use crate::util::{Bits, FixedBitSet, MathUtil};
use std::sync::atomic::{AtomicU64, Ordering};

/// The size of the inner windows matches are collected into.
///
/// Equivalent to the package-private `MaxScoreBulkScorer.INNER_WINDOW_SIZE`
/// constant.
pub const INNER_WINDOW_SIZE: i32 = 1 << 12;

/// A wrapper around a [`FixedBitSet`] that supports setting an offset.
///
/// Equivalent to the private `MaxScoreBulkScorer.OffsetBits`.
#[derive(Debug)]
struct OffsetBits {
    bits: FixedBitSet,
    max_doc: i32,
    offset: i32,
}

impl OffsetBits {
    fn new(bits: FixedBitSet, max_doc: i32) -> Self {
        Self {
            bits,
            max_doc,
            offset: 0,
        }
    }

    fn set_offset(&mut self, offset: i32) {
        debug_assert!(offset < self.max_doc);
        self.offset = offset;
    }
}

impl Bits for OffsetBits {
    #[inline]
    fn get(&self, index: usize) -> bool {
        debug_assert!(
            self.offset as usize <= index
                && index - (self.offset as usize) < self.bits.length()
                && index < self.max_doc as usize
        );
        self.bits.get(index - self.offset as usize)
    }

    fn length(&self) -> usize {
        self.max_doc as usize
    }

    /// The default loop over the words of the window.
    ///
    /// PERF: the bits of eight documents are gathered first, and the eight are
    /// copied, without a branch per document, only when one of them is set. A
    /// sparse filter then stores next to nothing, as with the branch of Java's
    /// loop, and a dense one costs no misprediction.
    fn retain_set(&self, docs: &mut [i32], features: &mut [f32]) -> usize {
        const LANES: usize = 8;
        let words: &[AtomicU64; WINDOW_WORDS] = window_words(&self.bits);
        // `get`, as 0 or 1; the documents are in the window by contract.
        let bit = |doc: i32| {
            let index = (doc - self.offset) as usize;
            debug_assert!(index < INNER_WINDOW_SIZE as usize);
            let word = words[(index >> 6) % WINDOW_WORDS].load(Ordering::Relaxed);
            (word >> (index & 63)) as usize & 1
        };
        let features = &mut features[..docs.len()];
        let mut new_size = 0;
        let chunked = docs.len() - docs.len() % LANES;
        for start in (0..chunked).step_by(LANES) {
            let chunk: [i32; LANES] = *docs[start..]
                .first_chunk()
                .expect("INVARIANT: a whole chunk is left");
            let set = chunk
                .iter()
                .rev()
                .fold(0, |set, &doc| (set << 1) | bit(doc));
            if set == 0 {
                continue;
            }
            let values: [f32; LANES] = *features[start..]
                .first_chunk()
                .expect("INVARIANT: a whole chunk is left");
            for (lane, (doc, value)) in chunk.into_iter().zip(values).enumerate() {
                docs[new_size] = doc;
                features[new_size] = value;
                new_size += (set >> lane) & 1;
            }
        }
        for i in chunked..docs.len() {
            let doc = docs[i];
            docs[new_size] = doc;
            features[new_size] = features[i];
            new_size += bit(doc);
        }
        new_size
    }
}

/// The number of words of a bit set of [`INNER_WINDOW_SIZE`] bits.
const WINDOW_WORDS: usize = INNER_WINDOW_SIZE as usize / 64;

/// The words of a window's bit set, as an array.
#[inline]
fn window_words(bits: &FixedBitSet) -> &[AtomicU64; WINDOW_WORDS] {
    bits.get_bits()
        .first_chunk()
        .expect("INVARIANT: a window's bit set has INNER_WINDOW_SIZE bits")
}

/// The two views of the filter that the leap-frog loop calls per document.
///
/// Equivalent to `filter.approximation` and `filter.twoPhaseView` of
/// `MaxScoreBulkScorer.fillScoreBufferViaLeapFrog`.
pub(crate) trait LeapFrogFilter {
    /// `filter.approximation.advance(target)`.
    fn advance(&mut self, target: i32) -> Result<i32>;

    /// `filter.twoPhaseView == null || filter.twoPhaseView.matches()`.
    fn matches(&mut self) -> Result<bool>;
}

impl LeapFrogFilter for DisiWrapper {
    #[inline(always)]
    fn advance(&mut self, target: i32) -> Result<i32> {
        self.approximation_advance(target)
    }

    #[inline(always)]
    fn matches(&mut self) -> Result<bool> {
        DisiWrapper::matches(self)
    }
}

/// A term used as a filter, which has no two-phase view.
impl LeapFrogFilter for TermScorer {
    #[inline(always)]
    fn advance(&mut self, target: i32) -> Result<i32> {
        self.advance_static(target)
    }

    #[inline(always)]
    fn matches(&mut self) -> Result<bool> {
        Ok(true)
    }
}

/// What `MaxScoreBulkScorer.fillScoreBufferViaLeapFrog(DisiWrapper, Bits, int)`
/// reads and writes, besides the filter.
struct LeapFrogWindow<'a> {
    wrappers: &'a mut [DisiWrapper],
    essential_queue: &'a mut DisiPriorityQueue,
    buffer: &'a mut DocAndScoreAccBuffer,
    /// `filter.doc`.
    filter_doc: &'a mut i32,
    top: usize,
    accept_docs: Option<&'a dyn Bits>,
    inner_window_max: i32,
}

impl LeapFrogWindow<'_> {
    /// The loop of the private
    /// `MaxScoreBulkScorer.fillScoreBufferViaLeapFrog(DisiWrapper, Bits, int)`.
    ///
    /// PERF: compiled once per kind of filter, so that its advance and its
    /// confirmation are direct calls, which the JIT inlines in Java.
    fn leap_frog<F: LeapFrogFilter>(self, filter: &mut F) -> Result<()> {
        let Self {
            wrappers,
            essential_queue,
            buffer,
            filter_doc,
            mut top,
            accept_docs,
            inner_window_max,
        } = self;
        let mut update_top = |wrappers: &[DisiWrapper]| {
            essential_queue
                .update_top(wrappers)
                .expect("INVARIANT: the essential queue is non-empty")
        };
        while wrappers[top].doc < inner_window_max {
            let doc = wrappers[top].doc;
            debug_assert!(*filter_doc <= doc); // invariant
            if *filter_doc < doc {
                *filter_doc = filter.advance(doc)?;
            }

            if *filter_doc != doc {
                loop {
                    let clause = &mut wrappers[top];
                    clause.doc = clause.iterator_advance(*filter_doc)?;
                    top = update_top(wrappers);
                    if wrappers[top].doc >= *filter_doc {
                        break;
                    }
                }
            } else {
                let matched =
                    accept_docs.is_none_or(|bits| bits.get(doc as usize)) && filter.matches()?;
                let mut score = 0.0f64;
                loop {
                    let clause = &mut wrappers[top];
                    if matched {
                        score += f64::from(clause.score()?);
                    }
                    clause.doc = clause.iterator_next_doc()?;
                    top = update_top(wrappers);
                    if wrappers[top].doc != doc {
                        break;
                    }
                }

                if matched {
                    let size = buffer.size;
                    buffer.grow(size + 1);
                    buffer.docs[size] = doc;
                    buffer.scores[size] = score;
                    buffer.size += 1;
                }
            }
        }
        Ok(())
    }
}

/// A [`BulkScorer`] implementing the MAXSCORE algorithm over impact-based score
/// upper bounds.
///
/// Equivalent to the `final class
/// org.apache.lucene.search.MaxScoreBulkScorer`.
///
/// **Divergence from Lucene 10.6.1.** Java's `allScorers` array holds
/// `DisiWrapper` references that the essential-clause heap also holds, and
/// `partitionScorers` permutes that array in place. Rust forbids the aliasing,
/// so the wrappers live in one array in construction order and both
/// `all_scorers` and the heap hold **positions** into it; the permutation and
/// the heap are unchanged.
pub struct MaxScoreBulkScorer {
    max_doc: i32,
    /// The clauses, in construction order.
    wrappers: Vec<DisiWrapper>,
    /// Positions of the clauses, sorted by increasing max score.
    all_scorers: Vec<usize>,
    scratch: Vec<usize>,
    /// `maxWindowScore / max(1, cost)` of each clause, by position in
    /// `wrappers`: the order `partitionScorers` sorts by.
    sort_keys: Vec<f64>,
    /// The last clauses of `all_scorers` that are "essential", that is,
    /// required for a match to have a competitive score.
    essential_queue: DisiPriorityQueue,
    /// Index of the first essential scorer: `essential_queue` contains all the
    /// clauses from `all_scorers[first_essential_scorer..]`. All the clauses
    /// below this index are non-essential.
    first_essential_scorer: usize,
    /// Index of the first clause that is required: this clause and all the
    /// following ones are required for a document to match.
    first_required_scorer: usize,
    /// The minimum value of the minimum competitive score that would produce a
    /// more favorable partitioning.
    next_min_competitive_score: f32,
    cost: i64,
    scorable: SimpleScorable,
    max_score_sums: Vec<f64>,
    filter: Option<DisiWrapper>,

    window_matches: FixedBitSet,
    window_scores: Vec<f64>,
    /// The filter's matches in the current inner window, when the bit set path
    /// is used.
    ///
    /// Equivalent to the private `filterMatchesBits` field.
    filter_matches_bits: Option<OffsetBits>,

    doc_and_score_buffer: DocAndFloatFeatureBuffer,
    doc_and_score_acc_buffer: DocAndScoreAccBuffer,

    /// Number of outer windows that have been evaluated.
    num_outer_windows: i32,
    /// Number of candidate matches so far.
    num_candidates: i32,
    /// Minimum window size; see [`compute_outer_window_max`](Self::compute_outer_window_max),
    /// which adjusts it based on the average number of candidate matches per
    /// outer window, to keep the per-window overhead under control.
    min_window_size: i32,
}

impl std::fmt::Debug for MaxScoreBulkScorer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MaxScoreBulkScorer")
            .field("clauses", &self.wrappers.len())
            .field("cost", &self.cost)
            .finish_non_exhaustive()
    }
}

impl MaxScoreBulkScorer {
    /// The package-private field `firstEssentialScorer`, read by
    /// `TestMaxScoreBulkScorer`; `pub` because the port has no package
    /// visibility.
    pub fn first_essential_scorer(&self) -> usize {
        self.first_essential_scorer
    }

    /// The package-private field `firstRequiredScorer`, read by
    /// `TestMaxScoreBulkScorer`.
    pub fn first_required_scorer(&self) -> usize {
        self.first_required_scorer
    }

    /// The package-private field `allScorers`, which `TestMaxScoreBulkScorer`
    /// shuffles: the positions of the clauses (see the type's divergence note).
    pub fn all_scorers_mut(&mut self) -> &mut [usize] {
        &mut self.all_scorers
    }

    /// `allScorers[i].scorer`, read by `TestMaxScoreBulkScorer`.
    pub fn all_scorer(&mut self, i: usize) -> &mut dyn Scorer {
        let position = self.all_scorers[i];
        self.wrappers[position].scorer()
    }

    /// The package-private field `scorable`, whose `minCompetitiveScore`
    /// `TestMaxScoreBulkScorer` sets.
    pub fn scorable_mut(&mut self) -> &mut SimpleScorable {
        &mut self.scorable
    }

    /// Builds a MAXSCORE bulk scorer.
    ///
    /// Equivalent to `MaxScoreBulkScorer(int, List<Scorer>, Scorer)`.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading the clause costs.
    pub fn new(
        max_doc: i32,
        scorers: Vec<Box<dyn Scorer>>,
        filter: Option<Box<dyn Scorer>>,
    ) -> Result<Self> {
        let filter = filter.map(|scorer| DisiWrapper::new(scorer, false));
        let num_scorers = scorers.len();
        let mut wrappers = Vec::with_capacity(num_scorers);
        let mut cost: i64 = 0;
        for scorer in scorers {
            let w = DisiWrapper::new(scorer, true);
            cost = cost.wrapping_add(w.cost);
            wrappers.push(w);
        }
        let all_scorers: Vec<usize> = (0..num_scorers).collect();
        let scratch = vec![0usize; num_scorers];
        let essential_queue = DisiPriorityQueue::of_max_size(num_scorers);
        let max_score_sums = vec![0.0f64; num_scorers];

        let mut filter_matches_bits = None;
        if let Some(filter) = filter.as_ref() {
            if max_doc >= INNER_WINDOW_SIZE {
                let mut min_scorer_cost = wrappers[0].cost;
                for w in wrappers.iter().skip(1) {
                    min_scorer_cost = min_scorer_cost.min(w.cost);
                }
                // Use the bitset filter path if either:
                //  - the sparsest disjunction scorer is denser than the filter,
                //    OR
                //  - there are many scorers and their combined cost is denser
                //    than the filter, so the candidate stream is dense enough to
                //    favor bulk bit-set gating over per-candidate filter
                //    advance()
                if min_scorer_cost >= filter.cost || (num_scorers > 4 && cost >= filter.cost) {
                    filter_matches_bits = Some(OffsetBits::new(
                        FixedBitSet::new(INNER_WINDOW_SIZE as usize),
                        max_doc,
                    ));
                }
            }
        }

        Ok(Self {
            max_doc,
            wrappers,
            all_scorers,
            scratch,
            sort_keys: Vec::with_capacity(num_scorers),
            essential_queue,
            first_essential_scorer: 0,
            first_required_scorer: 0,
            next_min_competitive_score: 0.0,
            cost,
            scorable: SimpleScorable::new(),
            max_score_sums,
            filter,
            window_matches: FixedBitSet::new(INNER_WINDOW_SIZE as usize),
            window_scores: vec![0.0; INNER_WINDOW_SIZE as usize],
            filter_matches_bits,
            doc_and_score_buffer: DocAndFloatFeatureBuffer::new(),
            // Not grown here: a window grows it when it is flushed.
            doc_and_score_acc_buffer: DocAndScoreAccBuffer::new(),
            num_outer_windows: 0,
            num_candidates: 0,
            min_window_size: 1,
        })
    }

    /// Equivalent to the private
    /// `MaxScoreBulkScorer.scoreInnerWindow(LeafCollector, Bits, int,
    /// DisiWrapper)`.
    fn score_inner_window(
        &mut self,
        collector: &mut dyn LeafCollector,
        accept_docs: Option<&dyn Bits>,
        max: i32,
    ) -> CollectionResult<()> {
        if self.filter.is_some() {
            return self.score_inner_window_with_filter(collector, accept_docs, max);
        }
        let top = self
            .essential_queue
            .top()
            .expect("INVARIANT: the essential queue is non-empty while scoring");
        let top2 = self.essential_queue.top2(&self.wrappers);
        match top2 {
            None => self.score_inner_window_single_essential_clause(collector, accept_docs, max),
            Some(top2) => {
                let top2_doc = self.wrappers[top2].doc;
                if top2_doc - INNER_WINDOW_SIZE / 2 >= self.wrappers[top].doc {
                    // The first half of the window would match a single clause.
                    // Let's collect this single clause until the next doc ID of
                    // the next clause.
                    self.score_inner_window_single_essential_clause(
                        collector,
                        accept_docs,
                        max.min(top2_doc),
                    )
                } else {
                    self.score_inner_window_multiple_essential_clauses(collector, accept_docs, max)
                }
            }
        }
    }

    /// Equivalent to the private
    /// `MaxScoreBulkScorer.scoreInnerWindowWithFilter(LeafCollector, Bits, int,
    /// DisiWrapper)`.
    fn score_inner_window_with_filter(
        &mut self,
        collector: &mut dyn LeafCollector,
        accept_docs: Option<&dyn Bits>,
        max: i32,
    ) -> CollectionResult<()> {
        let mut top = self
            .essential_queue
            .top()
            .expect("INVARIANT: the essential queue is non-empty while scoring");
        debug_assert!(self.wrappers[top].doc < max);
        let filter_doc = self
            .filter
            .as_ref()
            .expect("INVARIANT: this path only runs with a filter")
            .doc;
        while self.wrappers[top].doc < filter_doc {
            // Must use the iterator as `top` might be a two-phase iterator
            let next = self.wrappers[top].iterator_advance(filter_doc)?;
            self.wrappers[top].doc = next;
            top = self
                .essential_queue
                .update_top(&self.wrappers)
                .expect("INVARIANT: the essential queue is non-empty");
        }

        if self.wrappers[top].doc >= max {
            return Ok(());
        }

        // Only score an inner window, after that we'll check if the min
        // competitive score has increased enough for a more favorable
        // partitioning to be used.
        let inner_window_min = self.wrappers[top].doc;
        let inner_window_max =
            MathUtil::unsigned_min(max, inner_window_min.wrapping_add(INNER_WINDOW_SIZE));

        self.doc_and_score_acc_buffer.size = 0;
        if self.filter_matches_bits.is_none() {
            self.fill_score_buffer_via_leap_frog(top, accept_docs, inner_window_max)?;
        } else {
            self.fill_score_buffer_via_bit_set(top, accept_docs, inner_window_max)?;
        }

        let first_essential_scorer = self.first_essential_scorer;
        self.score_non_essential_clauses(collector, first_essential_scorer)
    }

    /// Equivalent to the private
    /// `MaxScoreBulkScorer.fillScoreBufferViaBitSet(DisiWrapper, Bits, int)`.
    fn fill_score_buffer_via_bit_set(
        &mut self,
        top: usize,
        accept_docs: Option<&dyn Bits>,
        inner_window_max: i32,
    ) -> Result<()> {
        let inner_window_min = self.wrappers[top].doc;
        // Moved out for the length of the window, so that the clauses can read
        // it as their accept docs while `self` is borrowed mutably; an error
        // below ends the search, and with it this scorer.
        let mut filter_matches_bits = self
            .filter_matches_bits
            .take()
            .expect("INVARIANT: this path only runs with a filter bit set");
        {
            let filter_matches = &mut filter_matches_bits.bits;
            filter_matches.clear_all();
            let filter = self
                .filter
                .as_mut()
                .expect("INVARIANT: this path only runs with a filter");
            if filter.doc < inner_window_max {
                if filter.doc < inner_window_min {
                    filter.doc = filter.approximation().advance(inner_window_min)?;
                }
                if filter.doc < inner_window_max {
                    match filter.two_phase_view() {
                        Some(two_phase) => two_phase.into_bit_set(
                            inner_window_max,
                            filter_matches,
                            inner_window_min,
                        )?,
                        None => filter.approximation().into_bit_set(
                            inner_window_max,
                            filter_matches,
                            inner_window_min,
                        )?,
                    }
                    filter.doc = filter.approximation().doc_id();
                }
            }
            if let Some(accept_docs) = accept_docs {
                accept_docs.apply_mask(filter_matches, inner_window_min as usize)?;
            }
        }
        filter_matches_bits.set_offset(inner_window_min);

        let inner_window_size = inner_window_max - inner_window_min;
        // Collect matches of essential clauses into a bitset, checking the
        // filter via a bitset lookup before the scores are computed.
        self.collect_essential_scores_into_window(
            top,
            inner_window_max,
            inner_window_min,
            Some(&filter_matches_bits),
        )?;
        self.filter_matches_bits = Some(filter_matches_bits);
        self.flush_window_to_doc_and_score_acc_buffer(inner_window_min, inner_window_size);
        Ok(())
    }

    /// Equivalent to the private
    /// `MaxScoreBulkScorer.fillScoreBufferViaLeapFrog(DisiWrapper, Bits, int)`.
    fn fill_score_buffer_via_leap_frog(
        &mut self,
        top: usize,
        accept_docs: Option<&dyn Bits>,
        inner_window_max: i32,
    ) -> Result<()> {
        let Self {
            wrappers,
            essential_queue,
            filter,
            doc_and_score_acc_buffer: buffer,
            ..
        } = self;
        let filter = filter
            .as_mut()
            .expect("INVARIANT: this path only runs with a filter");
        let mut filter_doc = filter.doc;
        let window = LeapFrogWindow {
            wrappers,
            essential_queue,
            buffer,
            filter_doc: &mut filter_doc,
            top,
            accept_docs,
            inner_window_max,
        };
        let result = if let Some(term) = filter.term_scorer_mut() {
            window.leap_frog(term)
        } else if let Some(mut range) = filter
            .two_phase_view()
            .and_then(|two_phase| two_phase.numeric_range_filter())
        {
            window.leap_frog(&mut range)
        } else {
            window.leap_frog(filter)
        };
        filter.doc = filter_doc;
        result
    }

    /// Collects matches of the essential clauses into `window_matches` and
    /// `window_scores`. The caller fills `doc_and_score_acc_buffer` from the
    /// window afterwards.
    ///
    /// `accept_docs` is passed to [`Scorer::next_docs_and_scores`], so that
    /// the documents it rejects are not scored.
    ///
    /// Equivalent to the private
    /// `MaxScoreBulkScorer.collectEssentialScoresIntoWindow(DisiWrapper, int,
    /// int, Bits)`.
    fn collect_essential_scores_into_window(
        &mut self,
        mut top: usize,
        inner_window_max: i32,
        inner_window_min: i32,
        accept_docs: Option<&dyn Bits>,
    ) -> Result<()> {
        loop {
            loop {
                {
                    let Self {
                        wrappers,
                        doc_and_score_buffer,
                        ..
                    } = self;
                    wrappers[top].scorer().next_docs_and_scores(
                        inner_window_max,
                        accept_docs,
                        doc_and_score_buffer,
                    )?;
                }
                if self.doc_and_score_buffer.size == 0 {
                    break;
                }
                // PERF: the batch is read through zipped slices, and the
                // window's words and scores are borrowed once per batch.
                let Self {
                    doc_and_score_buffer,
                    window_matches,
                    window_scores,
                    ..
                } = self;
                let words = window_words(window_matches);
                let window_scores: &mut [f64; INNER_WINDOW_SIZE as usize] = window_scores
                    .first_chunk_mut()
                    .expect("INVARIANT: the window has INNER_WINDOW_SIZE scores");
                let size = doc_and_score_buffer.size;
                let batch = doc_and_score_buffer.docs[..size]
                    .iter()
                    .zip(&doc_and_score_buffer.features[..size]);
                for (&doc, &score) in batch {
                    let i = (doc - inner_window_min) as usize;
                    window_scores[i] += f64::from(score);
                    // `windowMatches.set(i)`: this scorer is the only writer.
                    let word = &words[i >> 6];
                    word.store(
                        word.load(Ordering::Relaxed) | 1u64 << (i & 63),
                        Ordering::Relaxed,
                    );
                }
            }

            self.wrappers[top].doc = self.wrappers[top].iterator().doc_id();
            top = self
                .essential_queue
                .update_top(&self.wrappers)
                .expect("INVARIANT: the essential queue is non-empty");
            if self.wrappers[top].doc >= inner_window_max {
                break;
            }
        }
        Ok(())
    }

    /// Flushes `window_matches` and `window_scores` into the accumulation
    /// buffer.
    ///
    /// Equivalent to the private
    /// `MaxScoreBulkScorer.flushWindowToDocAndScoreAccBuffer(int, int)`.
    fn flush_window_to_doc_and_score_acc_buffer(
        &mut self,
        inner_window_min: i32,
        inner_window_size: i32,
    ) {
        self.doc_and_score_acc_buffer
            .grow_no_copy(inner_window_size as usize);
        self.doc_and_score_acc_buffer.size = 0;
        let Self {
            window_matches,
            window_scores,
            doc_and_score_acc_buffer,
            ..
        } = self;
        // PERF: `windowMatches.forEach(0, innerWindowSize, 0, ...)` and
        // `windowMatches.clear(0, innerWindowSize)` in one pass over the words
        // of the window, which hold no bit past it: the hits of a word go to a
        // slice of its cardinality.
        let num_words = (inner_window_size as usize).div_ceil(64);
        let words = window_words(window_matches)[..num_words].iter();
        let mut size = 0;
        for (w, (word, scores)) in words.zip(window_scores.as_chunks_mut::<64>().0).enumerate() {
            let mut bits = word.load(Ordering::Relaxed);
            if bits == 0 {
                continue;
            }
            word.store(0, Ordering::Relaxed);
            let base = inner_window_min + (w << 6) as i32;
            let end = size + bits.count_ones() as usize;
            let hit_docs = &mut doc_and_score_acc_buffer.docs[size..end];
            let hit_scores = &mut doc_and_score_acc_buffer.scores[size..end];
            for (doc, score) in hit_docs.iter_mut().zip(hit_scores) {
                let ntz = bits.trailing_zeros();
                *doc = base + ntz as i32;
                *score = std::mem::take(&mut scores[ntz as usize & 63]);
                bits &= bits - 1;
            }
            size = end;
        }
        doc_and_score_acc_buffer.size = size;
    }

    /// Equivalent to the private
    /// `MaxScoreBulkScorer.scoreInnerWindowSingleEssentialClause(LeafCollector,
    /// Bits, int)`.
    fn score_inner_window_single_essential_clause(
        &mut self,
        collector: &mut dyn LeafCollector,
        accept_docs: Option<&dyn Bits>,
        up_to: i32,
    ) -> CollectionResult<()> {
        let top = self
            .essential_queue
            .top()
            .expect("INVARIANT: the essential queue is non-empty while scoring");

        // Single essential clause in this window: we can iterate it directly and
        // skip the bitset. This is a common case for 2-clause queries.
        loop {
            {
                let Self {
                    wrappers,
                    doc_and_score_buffer,
                    ..
                } = self;
                wrappers[top].scorer().next_docs_and_scores(
                    up_to,
                    accept_docs,
                    doc_and_score_buffer,
                )?;
            }
            if self.doc_and_score_buffer.size == 0 {
                break;
            }
            self.doc_and_score_acc_buffer
                .copy_from(&self.doc_and_score_buffer);
            let first_essential_scorer = self.first_essential_scorer;
            self.score_non_essential_clauses(collector, first_essential_scorer)?;
        }

        self.wrappers[top].doc = self.wrappers[top].iterator().doc_id();
        self.essential_queue.update_top(&self.wrappers);
        Ok(())
    }

    /// Equivalent to the private
    /// `MaxScoreBulkScorer.scoreInnerWindowMultipleEssentialClauses(
    /// LeafCollector, Bits, int)`.
    fn score_inner_window_multiple_essential_clauses(
        &mut self,
        collector: &mut dyn LeafCollector,
        accept_docs: Option<&dyn Bits>,
        max: i32,
    ) -> CollectionResult<()> {
        let top = self
            .essential_queue
            .top()
            .expect("INVARIANT: the essential queue is non-empty while scoring");

        let inner_window_min = self.wrappers[top].doc;
        let inner_window_max =
            MathUtil::unsigned_min(max, inner_window_min.wrapping_add(INNER_WINDOW_SIZE));
        let inner_window_size = inner_window_max - inner_window_min;

        // Collect matches of essential clauses into a bitset
        self.collect_essential_scores_into_window(
            top,
            inner_window_max,
            inner_window_min,
            accept_docs,
        )?;
        self.flush_window_to_doc_and_score_acc_buffer(inner_window_min, inner_window_size);

        let first_essential_scorer = self.first_essential_scorer;
        self.score_non_essential_clauses(collector, first_essential_scorer)
    }

    /// Equivalent to the private
    /// `MaxScoreBulkScorer.computeOuterWindowMax(int)`.
    fn compute_outer_window_max(&mut self, window_min: i32) -> Result<i32> {
        // Only use essential scorers to compute the window's max doc ID, in
        // order to avoid constantly recomputing max scores over small windows
        let len = self.all_scorers.len();
        let first_window_lead = self.first_essential_scorer.min(len - 1);
        let mut window_max = NO_MORE_DOCS;
        let filter_cost = self.filter.as_ref().map(|filter| filter.cost);
        for i in first_window_lead..len {
            let position = self.all_scorers[i];
            let cost = self.wrappers[position].cost;
            if filter_cost.is_none_or(|filter_cost| cost >= filter_cost) {
                let doc = self.wrappers[position].doc;
                let up_to = self.wrappers[position]
                    .scorer()
                    .advance_shallow(doc.max(window_min))?;
                // up_to is inclusive
                window_max = MathUtil::unsigned_min(window_max, up_to.wrapping_add(1));
            }
        }

        if len - first_window_lead > 1 {
            // The more clauses we consider to compute outer windows, the higher
            // the chances that one of these clauses has a block boundary in the
            // next few doc IDs. This situation can result in more time spent
            // computing maximum scores per outer window than evaluating hits. To
            // avoid such situations, we target at least 32 candidate matches per
            // clause per outer window on average, to make sure we amortize the
            // cost of computing maximum scores.
            let threshold = i64::from(self.num_outer_windows) * 32i64 * len as i64;
            if i64::from(self.num_candidates) < threshold {
                self.min_window_size = (self.min_window_size << 1).min(INNER_WINDOW_SIZE);
            } else {
                self.min_window_size = 1;
            }

            let min_window_max =
                MathUtil::unsigned_min(i32::MAX, window_min.wrapping_add(self.min_window_size));
            window_max = window_max.max(min_window_max);
        }

        Ok(window_max)
    }

    /// Equivalent to the package-private
    /// `MaxScoreBulkScorer.updateMaxWindowScores(int, int)`; `pub` because
    /// the port has no package visibility (`TestMaxScoreBulkScorer` calls it).
    ///
    /// # Errors
    ///
    /// Propagates any I/O error raised while reading score upper bounds.
    pub fn update_max_window_scores(&mut self, window_min: i32, window_max: i32) -> Result<()> {
        for position in 0..self.wrappers.len() {
            if self.wrappers[position].doc < window_max {
                if self.wrappers[position].doc < window_min {
                    // Make sure to advance shallow if necessary to get as good
                    // score upper bounds as possible.
                    self.wrappers[position]
                        .scorer()
                        .advance_shallow(window_min)?;
                }
                self.wrappers[position].max_window_score = self.wrappers[position]
                    .scorer()
                    .get_max_score(window_max - 1)?;
            } else {
                // This scorer has no documents in the considered window.
                self.wrappers[position].max_window_score = 0.0;
            }
        }
        Ok(())
    }

    /// Equivalent to the private
    /// `MaxScoreBulkScorer.scoreNonEssentialClauses(LeafCollector,
    /// DocAndScoreAccBuffer, int)`.
    fn score_non_essential_clauses(
        &mut self,
        collector: &mut dyn LeafCollector,
        num_non_essential_clauses: usize,
    ) -> CollectionResult<()> {
        self.num_candidates = self
            .num_candidates
            .wrapping_add(self.doc_and_score_acc_buffer.size as i32);

        let num_scorers = self.all_scorers.len() as i32;
        for i in (0..num_non_essential_clauses).rev() {
            let position = self.all_scorers[i];
            debug_assert!(
                self.scorable.min_competitive_score() > 0.0,
                "All clauses are essential if minCompetitiveScore is equal to zero"
            );

            ScorerUtil::filter_competitive_hits(
                &mut self.doc_and_score_acc_buffer,
                self.max_score_sums[i],
                self.scorable.min_competitive_score(),
                num_scorers,
            )?;

            {
                let Self {
                    wrappers,
                    doc_and_score_acc_buffer,
                    ..
                } = self;
                let wrapper = &mut wrappers[position];
                // The iterator and the scorable are two views of the same
                // clause; Java holds them in two fields, this port re-borrows
                // each in turn.
                if i >= self.first_required_scorer {
                    // `ScorerUtil.applyRequiredClause(docAndScoreAccBuffer,
                    // w.iterator, w.scorable)` (`MaxScoreBulkScorer.java:461`).
                    wrapper.apply_required_clause(doc_and_score_acc_buffer)?;
                } else {
                    // `ScorerUtil.applyOptionalClause(...)`
                    // (`MaxScoreBulkScorer.java:463`).
                    wrapper.apply_optional_clause(doc_and_score_acc_buffer)?;
                }
            }
            self.wrappers[position].doc = self.wrappers[position].iterator().doc_id();
        }

        {
            let Self {
                scorable,
                doc_and_score_acc_buffer,
                ..
            } = self;
            let size = doc_and_score_acc_buffer.size;
            let hits = doc_and_score_acc_buffer.docs[..size]
                .iter()
                .zip(&doc_and_score_acc_buffer.scores[..size]);
            for (&doc, &score) in hits {
                scorable.set_score(score as f32);
                collector.collect(doc, scorable)?;
            }
        }
        Ok(())
    }

    /// Partitions the clauses into essential and non-essential ones.
    ///
    /// Equivalent to the package-private
    /// `MaxScoreBulkScorer.partitionScorers()`; `pub` because the port has
    /// no package visibility (`TestMaxScoreBulkScorer` calls it).
    pub fn partition_scorers(&mut self) -> bool {
        // Partitioning scorers is an optimization problem: the optimal set of
        // non-essential scorers is the subset of scorers whose sum of max window
        // scores is less than the minimum competitive score that maximizes the
        // sum of costs. Computing the optimal solution would take
        // O(2^num_clauses). As a first approximation, we take the first scorers
        // sorted by max_window_score / cost whose sum of max scores is less than
        // the minimum competitive score.
        let len = self.all_scorers.len();
        self.scratch[..len].copy_from_slice(&self.all_scorers[..len]);
        let wrappers = &self.wrappers;
        // PERF: the sort keys, computed once per clause instead of twice per
        // comparison as Java's comparator does.
        self.sort_keys.clear();
        self.sort_keys.extend(
            wrappers
                .iter()
                .map(|w| f64::from(w.max_window_score) / w.cost.max(1) as f64),
        );
        let sort_keys = &self.sort_keys;
        self.scratch[..len]
            .sort_by(|&a, &b| crate::util::java_double_compare(sort_keys[a], sort_keys[b]));

        let mut max_score_sum = 0.0f64;
        self.first_essential_scorer = 0;
        self.next_min_competitive_score = f32::INFINITY;
        for i in 0..len {
            let w = self.scratch[i];
            let new_max_score_sum = max_score_sum + f64::from(self.wrappers[w].max_window_score);
            let max_score_sum_float = MathUtil::sum_upper_bound(
                new_max_score_sum,
                self.first_essential_scorer as i32 + 1,
            ) as f32;
            if max_score_sum_float < self.scorable.min_competitive_score() {
                max_score_sum = new_max_score_sum;
                self.all_scorers[self.first_essential_scorer] = w;
                self.max_score_sums[self.first_essential_scorer] = max_score_sum;
                self.first_essential_scorer += 1;
            } else {
                self.all_scorers[len - 1 - (i - self.first_essential_scorer)] = w;
                self.next_min_competitive_score =
                    java_math::min_f32(max_score_sum_float, self.next_min_competitive_score);
            }
        }

        self.first_required_scorer = len;

        if self.first_essential_scorer == len {
            return false;
        }

        self.essential_queue.clear();
        for i in self.first_essential_scorer..len {
            self.essential_queue
                .add(&self.wrappers, self.all_scorers[i]);
        }

        if self.first_essential_scorer == len - 1 {
            // single essential clause
            //
            // If there is a single essential clause and matching it plus all
            // non-essential clauses but the best one is not enough to yield a
            // competitive match, then we know that hits must match both the
            // essential clause and the best non-essential clause.
            self.first_required_scorer = len - 1;
            let mut max_required_score = f64::from(
                self.wrappers[self.all_scorers[self.first_essential_scorer]].max_window_score,
            );

            while self.first_required_scorer > 0 {
                let mut max_possible_score_without_previous_clause = max_required_score;
                if self.first_required_scorer > 1 {
                    max_possible_score_without_previous_clause +=
                        self.max_score_sums[self.first_required_scorer - 2];
                }
                if (max_possible_score_without_previous_clause as f32)
                    >= self.scorable.min_competitive_score()
                {
                    break;
                }
                // The sum of maximum scores ignoring the previous clause is less
                // than the minimum competitive score.
                self.first_required_scorer -= 1;
                max_required_score += f64::from(
                    self.wrappers[self.all_scorers[self.first_required_scorer]].max_window_score,
                );
            }
        }

        true
    }

    /// Returns the next candidate on or after `range_end`.
    ///
    /// Equivalent to the private `MaxScoreBulkScorer.nextCandidate(int)`.
    fn next_candidate(&self, range_end: i32) -> i32 {
        if range_end >= self.max_doc {
            return NO_MORE_DOCS;
        }

        let mut next = NO_MORE_DOCS;
        for position in &self.all_scorers {
            let doc = self.wrappers[*position].doc;
            if doc < range_end {
                return range_end;
            }
            next = next.min(doc);
        }
        next
    }
}

impl BulkScorer for MaxScoreBulkScorer {
    fn score(
        &mut self,
        collector: &mut dyn LeafCollector,
        accept_docs: Option<&dyn Bits>,
        min: i32,
        max: i32,
    ) -> CollectionResult<i32> {
        collector.set_scorer(&mut self.scorable)?;

        // This scorer computes outer windows based on impacts that are stored in
        // the index. These outer windows should be small enough to provide good
        // upper bounds of scores, and big enough to make sure we spend more time
        // collecting docs than recomputing windows. Then within these outer
        // windows, it creates inner windows of size INNER_WINDOW_SIZE that help
        // collect matches into a bitset and save the overhead of rebalancing the
        // priority queue on every match.
        let mut outer_window_min = min;
        'outer: while outer_window_min < max {
            if let Some(filter) = self.filter.as_mut() {
                // The filter is a required clause, so nothing matches before
                // its next document. Advancing it first avoids computing score
                // bounds, which decodes impacts, over a range that the filter
                // cannot match. This matters most when the filter is much
                // sparser than the clauses, for example when it correlates
                // with the index sort.
                if filter.doc < outer_window_min {
                    filter.doc = filter.approximation().advance(outer_window_min)?;
                }
                if filter.doc > outer_window_min {
                    outer_window_min = filter.doc;
                    if outer_window_min >= max {
                        break;
                    }
                }
            }

            let mut outer_window_max = self.compute_outer_window_max(outer_window_min)?;
            outer_window_max = outer_window_max.min(max);

            loop {
                self.update_max_window_scores(outer_window_min, outer_window_max)?;
                if !self.partition_scorers() {
                    // No matches in this window
                    outer_window_min = outer_window_max;
                    continue 'outer;
                }

                // There is a dependency between windows and maximum scores, as
                // we compute windows based on maximum scores and maximum scores
                // based on windows. So the approach consists of starting by
                // computing a window based on the set of essential scorers from
                // the _previous_ window and then iteratively recompute maximum
                // scores and windows as long as the window size decreases.
                let new_outer_window_max = self.compute_outer_window_max(outer_window_min)?;
                if new_outer_window_max >= outer_window_max {
                    break;
                }
                outer_window_max = new_outer_window_max;
            }

            let mut top = self
                .essential_queue
                .top()
                .expect("INVARIANT: partitionScorers left the essential queue non-empty");
            while self.wrappers[top].doc < outer_window_min {
                let next = self.wrappers[top].iterator().advance(outer_window_min)?;
                self.wrappers[top].doc = next;
                top = self
                    .essential_queue
                    .update_top(&self.wrappers)
                    .expect("INVARIANT: the essential queue is non-empty");
            }

            while self.wrappers[top].doc < outer_window_max {
                self.score_inner_window(collector, accept_docs, outer_window_max)?;
                top = self
                    .essential_queue
                    .top()
                    .expect("INVARIANT: the essential queue is non-empty");
                if self.scorable.min_competitive_score() >= self.next_min_competitive_score {
                    // The minimum competitive score increased substantially, so
                    // we can now partition scorers in a more favorable way.
                    break;
                }
            }

            outer_window_min = self.wrappers[top].doc.min(outer_window_max);
            self.num_outer_windows += 1;
        }

        Ok(self.next_candidate(max))
    }

    fn cost(&self) -> i64 {
        self.cost
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #786: `retain_set` over the window's words keeps the entries
    /// `Bits::get` accepts, in order, wherever the window starts.
    #[test]
    fn offset_bits_retain_the_documents_whose_bit_is_set() {
        for offset in [0, 64, 5_000] {
            let mut bits = FixedBitSet::new(INNER_WINDOW_SIZE as usize);
            for i in (0..INNER_WINDOW_SIZE as usize).filter(|i| i % 7 == 0 || i % 64 == 63) {
                bits.set(i);
            }
            let mut window = OffsetBits::new(bits, 10_000);
            window.set_offset(offset);
            let docs: Vec<i32> = (0..INNER_WINDOW_SIZE)
                .filter(|i| i % 3 != 1)
                .map(|i| offset + i)
                .collect();
            let expected: Vec<(i32, f32)> = docs
                .iter()
                .filter(|&&doc| window.get(doc as usize))
                .map(|&doc| (doc, doc as f32 * 0.5))
                .collect();
            let mut actual_docs = docs.clone();
            let mut features: Vec<f32> = docs.iter().map(|&doc| doc as f32 * 0.5).collect();
            let size = window.retain_set(&mut actual_docs, &mut features);
            let actual: Vec<(i32, f32)> =
                actual_docs.into_iter().zip(features).take(size).collect();
            assert_eq!(actual, expected, "offset {offset}");
        }
    }

    /// #786: a disjunction filtered by a numeric range whose confirmation runs
    /// in the leap-frog loop returns the documents in range, with the scores
    /// they have without the filter. The fields cover every state of a skip
    /// block: partial, absent, full, and full with missing values; one has no
    /// skipper. A third of the documents is deleted in the second pass.
    #[test]
    fn a_leap_frog_with_a_numeric_range_returns_the_documents_in_range() {
        use crate::document::{
            Document, SortedNumericDocValuesField, Store, StringField, TextField,
        };
        use crate::index::index_writer::IndexWriter;
        use crate::index::index_writer_config::IndexWriterConfig;
        use crate::index::merge_policy::NoMergePolicy;
        use crate::index::{directory_reader, IndexReader, Term};
        use crate::search::index_searcher::IndexSearcher;
        use crate::search::{BooleanQueryBuilder, Occur, Query, TermQuery, TopDocs};
        use crate::store::{ByteBuffersDirectory, Directory};
        use crate::util::BytesRef;
        use std::sync::Arc;

        type Value = fn(i64) -> Option<i64>;
        const DOCS: i64 = 20_000;
        const FIELDS: [(&str, Value); 4] = [
            ("noskip", |i| Some(i * 7919 % 1000)),
            ("partial", |i| Some(i % 20)),
            ("runs", |i| Some(i / 3000)),
            ("missing", |i| (i % 2 == 0).then_some(i / 5000)),
        ];

        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let config = IndexWriterConfig::new();
        config
            .set_merge_policy(Some(NoMergePolicy::instance()))
            .unwrap();
        let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
        for i in 0..DOCS {
            let mut body = String::new();
            for (term, period) in [("a", 2), ("b", 3), ("c", 11)] {
                if i % period == 0 {
                    body.push_str(&format!("{term} ").repeat(1 + (i % 5) as usize));
                }
            }
            let mut doc = Document::new();
            doc.add(TextField::new("body".to_string(), body, Store::NO).unwrap());
            doc.add(StringField::new("third".to_string(), (i % 3).to_string(), Store::NO).unwrap());
            for (name, value) in FIELDS {
                if let Some(value) = value(i) {
                    if name == "noskip" {
                        doc.add(SortedNumericDocValuesField::new(name, value));
                    } else {
                        doc.add(SortedNumericDocValuesField::indexed_field(name, value));
                    }
                }
            }
            writer.add_document(&doc).unwrap();
        }
        writer.commit().unwrap();

        let term = |field: &'static str, text: &str| -> Arc<dyn Query> {
            Arc::new(TermQuery::new(Term::new(
                field,
                BytesRef::new(text.as_bytes().to_vec()),
            )))
        };
        let or = |terms: &[&str]| -> Arc<dyn Query> {
            let mut builder = BooleanQueryBuilder::new();
            for text in terms {
                builder.add(term("body", text), Occur::SHOULD).unwrap();
            }
            Arc::new(builder.build())
        };
        let hits = |top: &TopDocs| -> Vec<(i32, u32)> {
            top.score_docs
                .iter()
                .map(|hit| (hit.doc, hit.score.to_bits()))
                .collect()
        };
        for deletes in [false, true] {
            if deletes {
                let term = Term::new("third", BytesRef::new(b"1".to_vec()));
                writer.delete_documents_by_terms(vec![term]).unwrap();
                writer.commit().unwrap();
            }
            let reader = directory_reader::open(Arc::clone(&dir)).unwrap() as Arc<dyn IndexReader>;
            assert_eq!(Arc::clone(&reader).leaves().unwrap().len(), 1);
            let mut searcher = IndexSearcher::new(reader).unwrap();
            searcher.set_query_cache(None);
            for terms in [&["a", "b"][..], &["a", "c"], &["a", "b", "c"]] {
                let all = searcher.search(or(terms), DOCS as i32).unwrap();
                for (name, value) in FIELDS {
                    for (min, max) in [(0, 0), (1, 3), (0, 299), (2, 1), (5, 5000)] {
                        let filter =
                            SortedNumericDocValuesField::new_slow_range_query(name, min, max);
                        let query = BooleanQueryBuilder::new()
                            .add(or(terms), Occur::MUST)
                            .unwrap()
                            .add(filter, Occur::FILTER)
                            .unwrap()
                            .build();
                        let query: Arc<dyn Query> = Arc::new(query);
                        let expected: Vec<(i32, u32)> = hits(&all)
                            .into_iter()
                            .filter(|&(doc, _)| {
                                value(i64::from(doc)).is_some_and(|v| (min..=max).contains(&v))
                            })
                            .collect();
                        for top in [50, DOCS as i32] {
                            let actual = searcher.search(Arc::clone(&query), top).unwrap();
                            let expected = &expected[..expected.len().min(top as usize)];
                            assert_eq!(
                                hits(&actual),
                                expected,
                                "{terms:?} {name} [{min}, {max}] top {top} deletes {deletes}"
                            );
                        }
                    }
                }
            }
        }
        writer.close().unwrap();
    }

    /// #786: a disjunction filtered by a term, an exact phrase or a sloppy
    /// phrase returns the documents the filter matches, with the scores they
    /// have without it. The frequent filters run in the leap-frog loop of the
    /// disjunctions with the rare term, and the rare ones fill the bit set.
    #[test]
    fn a_term_or_phrase_filter_returns_the_documents_it_matches() {
        use crate::document::{Document, Store, TextField};
        use crate::index::index_writer::IndexWriter;
        use crate::index::index_writer_config::IndexWriterConfig;
        use crate::index::merge_policy::NoMergePolicy;
        use crate::index::{directory_reader, IndexReader, Term};
        use crate::search::index_searcher::IndexSearcher;
        use crate::search::{
            BooleanQueryBuilder, Occur, PhraseQuery, PhraseQueryBuilder, Query, TermQuery, TopDocs,
        };
        use crate::store::{ByteBuffersDirectory, Directory};
        use crate::util::BytesRef;
        use std::sync::Arc;

        const DOCS: i32 = 20_000;
        // The filter field, by document; `rx ry` is the rare form of `x y`.
        const TEXTS: [&str; 6] = ["x y", "y x", "x z y", "x", "z x y x y", "y z z x"];
        let text = |i: i32| TEXTS[(i % 6) as usize];
        let rare = |i: i32| i % 37 == 0;

        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let config = IndexWriterConfig::new();
        config
            .set_merge_policy(Some(NoMergePolicy::instance()))
            .unwrap();
        let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
        for i in 0..DOCS {
            let mut body = String::new();
            for (term, period) in [("a", 2), ("b", 3), ("c", 11)] {
                if i % period == 0 {
                    body.push_str(&format!("{term} ").repeat(1 + (i % 5) as usize));
                }
            }
            let mut filter = text(i).to_string();
            if rare(i) {
                filter.push(' ');
                filter.push_str(&text(i).replace('x', "rx").replace('y', "ry"));
            }
            let mut doc = Document::new();
            doc.add(TextField::new("body".to_string(), body, Store::NO).unwrap());
            doc.add(TextField::new("filter".to_string(), filter, Store::NO).unwrap());
            writer.add_document(&doc).unwrap();
        }
        writer.commit().unwrap();
        writer.close().unwrap();

        let term = |field: &'static str, text: &str| {
            Term::new(field, BytesRef::new(text.as_bytes().to_vec()))
        };
        let phrase = |words: [&str; 2], slop: i32| -> Arc<dyn Query> {
            let mut builder = PhraseQueryBuilder::new();
            for word in words {
                builder.add(term("filter", word)).unwrap();
            }
            builder.set_slop(slop);
            let phrase: PhraseQuery = builder.build().unwrap();
            Arc::new(phrase)
        };
        // Sloppy: `y x` is two moves away from `x y`, `x z y` is one, and
        // `y z z x` is four.
        let exact = |i: i32| text(i).contains("x y");
        let sloppy = |i: i32| exact(i) || matches!(text(i), "x z y" | "y x");
        type Matches<'a> = Box<dyn Fn(i32) -> bool + 'a>;
        let filters: [(&str, Arc<dyn Query>, Matches); 6] = [
            (
                "term",
                Arc::new(TermQuery::new(term("filter", "y"))),
                Box::new(|i| text(i).contains('y')),
            ),
            (
                "rare term",
                Arc::new(TermQuery::new(term("filter", "ry"))),
                Box::new(|i| rare(i) && text(i).contains('y')),
            ),
            ("exact", phrase(["x", "y"], 0), Box::new(exact)),
            (
                "rare exact",
                phrase(["rx", "ry"], 0),
                Box::new(|i| rare(i) && exact(i)),
            ),
            ("sloppy", phrase(["x", "y"], 2), Box::new(sloppy)),
            (
                "rare sloppy",
                phrase(["rx", "ry"], 2),
                Box::new(|i| rare(i) && sloppy(i)),
            ),
        ];

        let or = |terms: &[&str]| -> Arc<dyn Query> {
            let mut builder = BooleanQueryBuilder::new();
            for text in terms {
                let query = Arc::new(TermQuery::new(term("body", text)));
                builder.add(query, Occur::SHOULD).unwrap();
            }
            Arc::new(builder.build())
        };
        let hits = |top: &TopDocs| -> Vec<(i32, u32)> {
            top.score_docs
                .iter()
                .map(|hit| (hit.doc, hit.score.to_bits()))
                .collect()
        };
        let reader = directory_reader::open(Arc::clone(&dir)).unwrap() as Arc<dyn IndexReader>;
        assert_eq!(Arc::clone(&reader).leaves().unwrap().len(), 1);
        let mut searcher = IndexSearcher::new(reader).unwrap();
        searcher.set_query_cache(None);
        for terms in [&["a", "b"][..], &["a", "c"], &["a", "b", "c"]] {
            let all = searcher.search(or(terms), DOCS).unwrap();
            for (name, filter, matches) in &filters {
                let query = BooleanQueryBuilder::new()
                    .add(or(terms), Occur::MUST)
                    .unwrap()
                    .add(Arc::clone(filter), Occur::FILTER)
                    .unwrap()
                    .build();
                let query: Arc<dyn Query> = Arc::new(query);
                let expected: Vec<(i32, u32)> = hits(&all)
                    .into_iter()
                    .filter(|&(doc, _)| matches(doc))
                    .collect();
                assert!(!expected.is_empty(), "{terms:?} {name}");
                for top in [50, DOCS] {
                    let actual = searcher.search(Arc::clone(&query), top).unwrap();
                    let expected = &expected[..expected.len().min(top as usize)];
                    assert_eq!(hits(&actual), expected, "{terms:?} {name} top {top}");
                }
            }
        }
    }
}
