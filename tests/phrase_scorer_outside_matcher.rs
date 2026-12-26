//! `PhraseScorer` over a [`PhraseMatcher`] that is not one of the crate's own.
//!
//! The scorer reaches the exact and the sloppy matcher by their concrete types;
//! any other implementation of the public trait goes through dynamic calls
//! (`src/search/phrase_scorer.rs`). Both ways must visit the same documents
//! with the same scores. The outside matcher here implements only the required
//! methods and forwards them to a matcher of the crate.

use std::sync::Arc;

use rucene::document::{Document, Store, TextField};
use rucene::error::Result;
use rucene::index::index_writer::IndexWriter;
use rucene::index::postings_enum::POSTINGS_ENUM_ALL;
use rucene::index::{directory_reader, IndexReader, IndexWriterConfig};
use rucene::index::{Term, TermStates};
use rucene::search::doc_id_set_iterator::NO_MORE_DOCS;
use rucene::search::phrase_matcher::SharedPostings;
use rucene::search::phrase_query::PostingsAndFreq;
use rucene::search::sim_scorer_source::SharedSimScorer;
use rucene::search::similarities::{BM25Similarity, Similarity};
use rucene::search::{
    DocIdSetIterator, ExactPhraseMatcher, IndexSearcher, PhraseImpactsDISI, PhraseMatcher,
    PhraseScorer, Scorable, ScoreMode, Scorer, SloppyPhraseMatcher, TwoPhaseIterator,
};
use rucene::store::{ByteBuffersDirectory, Directory};
use rucene::util::{BytesRef, FixedBitSet};

/// A matcher the scorer cannot know: it answers what `inner` answers, through
/// the required methods of the trait only.
struct OutsideMatcher<M: PhraseMatcher> {
    inner: M,
}

impl<M: PhraseMatcher> PhraseMatcher for OutsideMatcher<M> {
    fn approximation(&mut self) -> &mut dyn DocIdSetIterator {
        self.inner.approximation()
    }
    fn approximation_ref(&self) -> &dyn DocIdSetIterator {
        self.inner.approximation_ref()
    }
    fn max_freq(&mut self) -> Result<f32> {
        self.inner.max_freq()
    }
    fn reset_positions(&mut self) -> Result<()> {
        self.inner.reset_positions()
    }
    fn next_match(&mut self) -> Result<bool> {
        self.inner.next_match()
    }
    fn sloppy_weight(&self) -> f32 {
        self.inner.sloppy_weight()
    }
    fn start_position(&self) -> i32 {
        self.inner.start_position()
    }
    fn end_position(&self) -> i32 {
        self.inner.end_position()
    }
    fn start_offset(&self) -> Result<i32> {
        self.inner.start_offset()
    }
    fn end_offset(&self) -> Result<i32> {
        self.inner.end_offset()
    }
    fn get_match_cost(&self) -> f32 {
        self.inner.get_match_cost()
    }
    fn impacts_approximation(&mut self) -> &mut PhraseImpactsDISI {
        self.inner.impacts_approximation()
    }
}

/// An index of one segment whose documents hold words of a small vocabulary,
/// so that the phrase occurs in many of them, with several frequencies.
fn index() -> Result<Arc<dyn Directory>> {
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let writer = IndexWriter::new(Arc::clone(&dir), IndexWriterConfig::new())?;
    let mut state = 1u32;
    for _ in 0..600 {
        let mut text = String::new();
        let words = 3 + state % 23;
        for _ in 0..words {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            text.push_str(["quick", "brown", "fox"][(state >> 16) as usize % 3]);
            text.push(' ');
        }
        let mut doc = Document::new();
        doc.add(TextField::new("body", text, Store::NO)?);
        writer.add_document(&doc)?;
    }
    writer.force_merge(1)?;
    writer.commit()?;
    writer.close()?;
    Ok(dir)
}

/// The scorer of the phrase "quick brown" on the only leaf of `reader`, over
/// the matcher of the crate, or over the outside one.
fn scorer(
    reader: &Arc<dyn IndexReader>,
    slop: i32,
    score_mode: ScoreMode,
    outside: bool,
) -> Result<PhraseScorer> {
    let leaves = Arc::clone(reader).leaves()?;
    assert_eq!(leaves.len(), 1);
    let leaf = leaves[0].leaf_reader();
    let body_terms = leaf.terms("body")?.expect("body is indexed");
    let searcher = IndexSearcher::new(Arc::clone(reader))?;
    let mut postings = Vec::new();
    let mut statistics = Vec::new();
    for (position, word) in ["quick", "brown"].into_iter().enumerate() {
        let term = Term::new("body", BytesRef::new(word.as_bytes().to_vec()));
        let mut terms_enum = body_terms.iterator()?;
        assert!(terms_enum.seek_exact(term.bytes())?);
        postings.push(PostingsAndFreq::new(
            SharedPostings::new(terms_enum.impacts(POSTINGS_ENUM_ALL)?),
            position as i32,
            vec![term.clone()],
        ));
        let states = TermStates::build(&searcher, &term, true)?;
        statistics.push(searcher.term_statistics(
            &term,
            states.doc_freq()?,
            states.total_term_freq()?,
        )?);
    }
    let field_statistics = searcher
        .collection_statistics("body")?
        .expect("body is indexed");
    let sim_scorer: SharedSimScorer = Arc::from(Arc::new(BM25Similarity::new()).scorer_owned(
        1.0,
        &field_statistics,
        &statistics,
    ));
    let matcher: Box<dyn PhraseMatcher> = if slop == 0 {
        let inner = ExactPhraseMatcher::new(postings, score_mode, sim_scorer.clone(), 1.0)?;
        if outside {
            Box::new(OutsideMatcher { inner })
        } else {
            Box::new(inner)
        }
    } else {
        let inner =
            SloppyPhraseMatcher::new(postings, slop, score_mode, sim_scorer.clone(), 1.0, false)?;
        if outside {
            Box::new(OutsideMatcher { inner })
        } else {
            Box::new(inner)
        }
    };
    Ok(PhraseScorer::new(
        matcher,
        score_mode,
        sim_scorer,
        leaf.get_norm_values("body")?,
    ))
}

/// Every document the scorer reaches with `nextDoc()` (`step` 0) or with
/// `advance(doc + step)`, with the bits of its score. The minimum competitive
/// score is raised to `min_score` after the first hit when it is positive.
fn hits(scorer: &mut PhraseScorer, step: i32, min_score: f32) -> Result<Vec<(i32, u32)>> {
    let mut hits = Vec::new();
    let mut doc = scorer.iterator().next_doc()?;
    while doc != NO_MORE_DOCS {
        assert_eq!(Scorer::doc_id(scorer), doc);
        hits.push((doc, scorer.score()?.to_bits()));
        if hits.len() == 1 && min_score > 0.0 {
            scorer.set_min_competitive_score(min_score)?;
        }
        doc = if step == 0 {
            scorer.iterator().next_doc()?
        } else {
            scorer.iterator().advance(doc + step)?
        };
    }
    Ok(hits)
}

#[test]
fn a_matcher_outside_the_crate_scores_as_the_crates_own() -> Result<()> {
    let dir = index()?;
    let reader = directory_reader::open(dir)?;
    let reader = reader as Arc<dyn IndexReader>;
    let max_doc = reader.max_doc();
    for slop in [0, 2] {
        for score_mode in [ScoreMode::COMPLETE, ScoreMode::TOP_SCORES] {
            let make = |outside| scorer(&reader, slop, score_mode, outside);
            let all = hits(&mut make(false)?, 0, 0.0)?;
            assert!(all.len() > 100, "slop {slop}: {} hits", all.len());
            assert_eq!(hits(&mut make(true)?, 0, 0.0)?, all);
            for step in [1, 7, 130] {
                let expected = hits(&mut make(false)?, step, 0.0)?;
                assert_eq!(hits(&mut make(true)?, step, 0.0)?, expected);
            }

            let (mut own, mut outside) = (make(false)?, make(true)?);
            assert_eq!(own.match_cost().to_bits(), outside.match_cost().to_bits());
            assert_eq!(
                own.advance_shallow(0)?,
                outside.advance_shallow(0)?,
                "slop {slop}"
            );
            assert_eq!(
                own.get_max_score(NO_MORE_DOCS)?.to_bits(),
                outside.get_max_score(NO_MORE_DOCS)?.to_bits()
            );

            let bits = |mut scorer: PhraseScorer| -> Result<Vec<bool>> {
                let mut bit_set = FixedBitSet::new(max_doc as usize);
                TwoPhaseIterator::approximation(&mut scorer).next_doc()?;
                TwoPhaseIterator::into_bit_set(&mut scorer, max_doc, &mut bit_set, 0)?;
                Ok((0..max_doc as usize).map(|doc| bit_set.get(doc)).collect())
            };
            let matching = bits(make(false)?)?;
            assert_eq!(bits(make(true)?)?, matching);
            assert_eq!(matching.iter().filter(|&&bit| bit).count(), all.len());

            if score_mode == ScoreMode::TOP_SCORES {
                let mut scores: Vec<f32> = all.iter().map(|hit| f32::from_bits(hit.1)).collect();
                scores.sort_by(f32::total_cmp);
                let min_score = scores[scores.len() - 10];
                let competitive = hits(&mut make(false)?, 0, min_score)?;
                assert!(competitive.len() < all.len());
                assert_eq!(hits(&mut make(true)?, 0, min_score)?, competitive);
            }
        }
    }
    Ok(())
}
