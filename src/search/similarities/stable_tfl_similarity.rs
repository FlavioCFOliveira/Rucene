//! A similarity that needs no collection statistics, ported from
//! `org.apache.lucene.search.similarities.StableTflSimilarity` (since Lucene
//! 10.6.0).

use std::borrow::Borrow;
use std::fmt;
use std::sync::Arc;

use crate::error::{LuceneError, Result};
use crate::util::{java_math, ArrayUtil, BytesRef, UnicodeUtil};

use super::similarity_base::{length_table, norm_length};
use super::{
    java_fmt, BulkSimScorer, CollectionStatistics, Explanation, SimScorer, Similarity,
    TermStatistics,
};

/// Default `k1` value used in Lucene's implementation of BM25.
///
/// Equivalent to `StableTflSimilarity.DEFAULT_K1`.
pub const DEFAULT_K1: f32 = 1.2;

/// Empirical value of `c` derived from modeling term frequency in English
/// corpuses.
///
/// Equivalent to `StableTflSimilarity.DEFAULT_C`.
pub const DEFAULT_C: f32 = 0.917;

/// Multiplicative constant to term matching probability. Non-adjustable by
/// users.
const M: f32 = 0.00781;

/// Default term length if the term's bytes can't be decoded with UTF-8. This
/// is close to the average word length in English.
const NON_UTF_8_DEFAULT_TERM_LENGTH: f32 = 5.0;

/// StableTfl Similarity. A similarity algorithm that estimates term rarity
/// based on term length and document length, rather than relying on
/// corpus-level statistics like document frequency. The scores of a document
/// are therefore equal in every index, shard and point in time.
///
/// Inspired by BM25, this similarity model replaces IDF with a synthetic
/// function that increases with term length (as a proxy for rarity) and
/// adjusts based on document length.
///
/// Scoring formula:
///
/// ```text
/// tf = freq / (freq + k1)
/// p  = 1 - (1 - m * 2 ^ (-c * |t|)) ^ |d|
/// tr = log(1 + (1 - p + 0.05) / (p + 0.05))
/// score = boost * tr * tf
/// ```
///
/// This similarity is parameterized by:
///
/// * `k1` - saturation parameter for term frequency
/// * `c` - decay constant controlling how term length impacts rarity
///
/// The constant `m` is fixed internally and controls the base term-match
/// probability. Norms are those of every similarity that does not override
/// [`Similarity::compute_norm`].
///
/// This is experimental in Lucene (`@lucene.experimental`): its scores may
/// change in a later release.
///
/// Equivalent to `org.apache.lucene.search.similarities.StableTflSimilarity`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StableTflSimilarity {
    /// Controls non-linear term frequency normalization (saturation).
    k1: f32,
    /// Controls how much term length affects term rarity.
    c: f32,
}

impl Default for StableTflSimilarity {
    fn default() -> Self {
        Self {
            k1: DEFAULT_K1,
            c: DEFAULT_C,
        }
    }
}

impl StableTflSimilarity {
    /// StableTFL with these default values: `k1 = 1.2`, `c = 0.917`.
    ///
    /// Equivalent to `StableTflSimilarity()`.
    pub fn new() -> Self {
        Self::default()
    }

    /// StableTFL with the supplied parameter values.
    ///
    /// * `k1`: controls non-linear term frequency normalization (saturation)
    /// * `c`: controls how much term length affects term rarity (decay
    ///   constant)
    ///
    /// Equivalent to `StableTflSimilarity(float, float)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument)
    /// if `k1` or `c` is not finite or is negative.
    pub fn with_parameters(k1: f32, c: f32) -> Result<Self> {
        for (name, value) in [("k1", k1), ("c", c)] {
            if !value.is_finite() || value < 0.0 {
                return Err(LuceneError::illegal_argument(format!(
                    "illegal {name} value: {}, must be a non-negative finite value",
                    java_fmt::float_to_string(value)
                )));
            }
        }
        Ok(Self { k1, c })
    }

    /// Returns the `k1` parameter.
    ///
    /// Equivalent to `StableTflSimilarity.getK1()`.
    pub fn k1(&self) -> f32 {
        self.k1
    }

    /// Returns the `c` parameter.
    ///
    /// Equivalent to `StableTflSimilarity.getC()`.
    pub fn c(&self) -> f32 {
        self.c
    }

    /// The scorer both `scorer` and `scorer_owned` return: it holds everything
    /// it reads.
    fn new_scorer(&self, boost: f32, term_stats: &[TermStatistics]) -> TflScorer {
        let mut cache = [0.0f32; 256];
        let mut term_lengths = Vec::with_capacity(term_stats.len());
        let lengths = length_table();

        for stat in term_stats {
            let term_length = get_term_length(stat.term());
            term_lengths.push(term_length);
            for (entry, &doc_length) in cache.iter_mut().zip(lengths) {
                *entry += term_rarity(match_probability(self.c, term_length, doc_length));
            }
        }

        // Fold the constant boost into the per-doc-length cache so score()
        // doesn't repeat this multiply for every scored document.
        for entry in &mut cache {
            *entry *= boost;
        }

        TflScorer {
            boost,
            k1: self.k1,
            c: self.c,
            term_lengths,
            cache,
        }
    }
}

/// The probability that a term is present in a document with length
/// `doc_length`: `1 - (1 - m * 2 ^ (-c * termLength)) ^ docLength`.
///
/// `-c * termLength` is a `float` product; the rest is computed in `double`, as
/// in Java. The powers are [`java_math::pow`] and not the `f64::powf` of the
/// other similarities: the platform's `pow` can differ from Java's in the last
/// bit, which shows in the text of the explanation.
fn match_probability(c: f32, term_length: f32, doc_length: f32) -> f64 {
    let exponent = f64::from(-c * term_length);
    1.0 - java_math::pow(
        1.0 - f64::from(M) * java_math::pow(2.0, exponent),
        f64::from(doc_length),
    )
}

/// `(float) Math.log(1 + (1 - p + 0.05D) / (p + 0.05D))`: with
/// [`match_probability`], the private `StableTflSimilarity.tr(float, float)`.
fn term_rarity(p: f64) -> f32 {
    (1.0 + (1.0 - p + 0.05) / (p + 0.05)).ln() as f32
}

/// Returns the number of code points in this UTF-8 sequence. If an invalid
/// code point header byte occurs or the content is prematurely truncated,
/// returns [`NON_UTF_8_DEFAULT_TERM_LENGTH`].
///
/// Equivalent to the private `getTermLength(BytesRef)`, which catches
/// `IllegalArgumentException` and nothing else.
///
/// # Panics
///
/// Panics when `term_text` spans bytes its array does not hold: the
/// `ArrayIndexOutOfBoundsException` Java throws out of `scorer`.
fn get_term_length(term_text: &BytesRef) -> f32 {
    match UnicodeUtil::code_point_count(term_text) {
        Ok(count) => count as f32,
        Err(error) if error.is_illegal_argument_exception() => NON_UTF_8_DEFAULT_TERM_LENGTH,
        Err(error) => panic!("{error}"),
    }
}

/// `weight - weight / (1 + freq / k1)`, shared by the single and the bulk
/// paths so that both compute bit-identical scores.
///
/// In order to guarantee monotonicity with `freq` without promoting to
/// doubles, `freq / (freq + k1)` is rewritten to `1 - 1 / (1 + freq / k1)`.
/// `freq / k1` is guaranteed to be monotonic, and monotonicity is preserved
/// through composition via `x -> 1 + x` and `x -> 1 - 1 / x`. Finally, `weight *
/// (1 - 1 / (1 + freq / k1))` is expanded, which runs slightly faster.
#[inline]
fn do_score(weight: f32, freq: f32, k1: f32) -> f32 {
    weight - weight / (1.0 + freq / k1)
}

impl Similarity for StableTflSimilarity {
    /// Java `toString()`, which this similarity overrides.
    fn to_java_string(&self) -> String {
        self.to_string()
    }

    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.search.similarities.StableTflSimilarity"
    }

    /// Precomputes the weight of the 256 encoded document lengths, as the
    /// `final` `StableTflSimilarity.scorer` does; the collection statistics are
    /// not read.
    fn scorer<'a>(
        &'a self,
        boost: f32,
        _collection_stats: &CollectionStatistics,
        term_stats: &[TermStatistics],
    ) -> Box<dyn SimScorer + 'a> {
        Box::new(self.new_scorer(boost, term_stats))
    }

    /// Equivalent to [`Self::scorer`], whose scorer borrows nothing from the
    /// similarity. See [`Similarity::scorer_owned`].
    fn scorer_owned(
        self: Arc<Self>,
        boost: f32,
        _collection_stats: &CollectionStatistics,
        term_stats: &[TermStatistics],
    ) -> Box<dyn SimScorer + Send + Sync + 'static>
    where
        Self: 'static,
    {
        Box::new(self.new_scorer(boost, term_stats))
    }
}

/// Equivalent to the private nested class `StableTflSimilarity.TflScorer`.
#[derive(Debug)]
struct TflScorer {
    boost: f32,
    k1: f32,
    c: f32,
    /// The decoded UTF-8 term length (in code points) of each query term.
    term_lengths: Vec<f32>,
    /// The precomputed weight (boost times the summed term rarity of all query
    /// terms) for each encoded document length.
    cache: [f32; 256],
}

impl TflScorer {
    /// Equivalent to `explainTR(float, long)`.
    fn explain_term_rarity(&self, term_length: f32, norm: i64) -> Explanation {
        let doc_length = norm_length(norm);
        let p = match_probability(self.c, term_length, doc_length);
        let prob_explanation = Explanation::matched_static(
            p,
            "p, probability that the term appears in the doc, \
             computed as 1 - (1 - m * 2 ^ (-c * tl)) ^ dl from:",
            vec![
                Explanation::matched_static(
                    M,
                    "m, multiplicative constant to term match probability",
                    vec![],
                ),
                Explanation::matched_static(self.c, "c, decaying constant for term length", vec![]),
                Explanation::matched_static(term_length, "tl, term length", vec![]),
                Explanation::matched_static(doc_length, "dl, document length", vec![]),
            ],
        );
        Explanation::matched_static(
            term_rarity(p),
            "tr, term rarity, computed as log(1 + (1 - p + 0.05) / (p + 0.05)) from:",
            vec![prob_explanation],
        )
    }

    /// Equivalent to `explainTR(float[], long)`.
    fn explain_tr(&self, norm: i64) -> Explanation {
        if let [term_length] = self.term_lengths[..] {
            return self.explain_term_rarity(term_length, norm);
        }

        let mut tr = 0.0f64;
        let mut details = Vec::with_capacity(self.term_lengths.len());
        for &term_length in &self.term_lengths {
            let tr_explain = self.explain_term_rarity(term_length, norm);
            tr += f64::from(tr_explain.value().float_value());
            details.push(tr_explain);
        }
        Explanation::matched_static(tr, "tr, term rarity, computed as the sum of:", details)
    }

    /// Equivalent to `explainTF(Explanation)`.
    fn explain_tf(&self, freq: &Explanation) -> Explanation {
        Explanation::matched_static(
            1.0f32 - 1.0 / (1.0 + freq.value().float_value() / self.k1),
            "tf, computed as freq / (freq + k1) from:",
            vec![
                freq.clone(),
                Explanation::matched_static(self.k1, "k1, term saturation parameter", vec![]),
            ],
        )
    }
}

impl SimScorer for TflScorer {
    fn score(&self, freq: f32, encoded_norm: i64) -> f32 {
        do_score(self.cache[usize::from(encoded_norm as u8)], freq, self.k1)
    }

    fn explain(&self, freq: &Explanation, norm: i64) -> Explanation {
        Explanation::matched(
            self.score(freq.value().float_value(), norm),
            format!(
                "score(freq={}), computed as boost * tr * tf from:",
                freq.value()
            ),
            vec![
                Explanation::matched_static(self.boost, "boost", vec![]),
                self.explain_tf(freq),
                self.explain_tr(norm),
            ],
        )
    }

    fn as_bulk_sim_scorer(&self) -> Box<dyn BulkSimScorer + '_> {
        Box::new(TflBulkSimScorer {
            cache: &self.cache,
            k1: self.k1,
            weights: Vec::new(),
        })
    }

    /// The same bulk scorer over a copy of the weight cache, so that it can be
    /// kept beside this scorer.
    fn owned_bulk_sim_scorer(&self) -> Option<Box<dyn BulkSimScorer + Send + Sync>> {
        Some(Box::new(TflBulkSimScorer {
            cache: self.cache,
            k1: self.k1,
            weights: Vec::new(),
        }))
    }
}

/// The anonymous `BulkSimScorer` of `TflScorer.asBulkSimScorer`, over the
/// scorer's weight cache, borrowed or copied: the weights are looked up into a
/// reused buffer first, so that the scoring loop auto-vectorizes.
struct TflBulkSimScorer<C> {
    cache: C,
    k1: f32,
    weights: Vec<f32>,
}

impl<C: Borrow<[f32; 256]>> TflBulkSimScorer<C> {
    /// Fills `weights[..size]` from `norms`, growing it as Java's
    /// `ArrayUtil.oversize(size, Float.BYTES)` does.
    fn load_weights(&mut self, size: usize, norms: &[i64]) {
        if self.weights.len() < size {
            self.weights
                .resize(ArrayUtil::oversize(size, std::mem::size_of::<f32>()), 0.0);
        }
        let cache: &[f32; 256] = self.cache.borrow();
        for (weight, norm) in self.weights[..size].iter_mut().zip(&norms[..size]) {
            *weight = cache[usize::from(*norm as u8)];
        }
    }
}

impl<C: Borrow<[f32; 256]>> BulkSimScorer for TflBulkSimScorer<C> {
    fn score(&mut self, size: usize, freqs: &[f32], norms: &[i64], scores: &mut [f32]) {
        self.load_weights(size, norms);
        let k1 = self.k1;
        for ((score, freq), weight) in scores[..size]
            .iter_mut()
            .zip(&freqs[..size])
            .zip(&self.weights[..size])
        {
            *score = do_score(*weight, *freq, k1);
        }
    }

    fn score_in_place(&mut self, size: usize, freqs_and_scores: &mut [f32], norms: &[i64]) {
        self.load_weights(size, norms);
        let k1 = self.k1;
        for (value, weight) in freqs_and_scores[..size]
            .iter_mut()
            .zip(&self.weights[..size])
        {
            *value = do_score(*weight, *value, k1);
        }
    }
}

impl fmt::Display for StableTflSimilarity {
    /// Renders the similarity the way `StableTflSimilarity.toString()` does,
    /// with Java's `Float.toString` text of the parameters.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "StableTflSimilarity(k1={}, c={})",
            java_fmt::float_to_string(self.k1),
            java_fmt::float_to_string(self.c)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both bulk scorers, through both of their entry points, give the bits of
    /// the single scores, for growing and shrinking batches.
    #[test]
    fn bulk_scores_equal_single_scores() {
        let stats = CollectionStatistics::new("field", 4, 4, 3003, 2000).unwrap();
        let terms = ["photosynthesis", "a"]
            .map(|t| TermStatistics::new(BytesRef::from_char_sequence(t), 3, 3).unwrap());
        for (k1, c) in [(DEFAULT_K1, DEFAULT_C), (0.0, 0.0), (0.3, 5.0)] {
            let similarity = StableTflSimilarity::with_parameters(k1, c).unwrap();
            let scorer = similarity.scorer(2.5, &stats, &terms);
            let mut bulk = [
                scorer.as_bulk_sim_scorer(),
                scorer.owned_bulk_sim_scorer().unwrap(),
            ];
            for size in [0, 1, 7, 64, 1000, 3] {
                let freqs: Vec<f32> = (0..size).map(|i| (i % 37 + 1) as f32).collect();
                let norms: Vec<i64> = (0..size).map(|i| i64::from(i as u8 as i8)).collect();
                let expected: Vec<u32> = freqs
                    .iter()
                    .zip(&norms)
                    .map(|(&freq, &norm)| scorer.score(freq, norm).to_bits())
                    .collect();
                let bits = |scores: &[f32]| -> Vec<u32> {
                    scores.iter().map(|score| score.to_bits()).collect()
                };
                for bulk in &mut bulk {
                    let mut scores = vec![0.0; size];
                    bulk.score(size, &freqs, &norms, &mut scores);
                    assert_eq!(expected, bits(&scores));
                    let mut in_place = freqs.clone();
                    bulk.score_in_place(size, &mut in_place, &norms);
                    assert_eq!(expected, bits(&in_place));
                }
            }
        }
    }
}
