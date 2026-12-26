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

//! Port of `FacetCountsWithFilterQuery.java`, of the Java package
//! `org.apache.lucene.facet`.

use std::sync::Arc;

use rucene::error::Result;
use rucene::index::multi_reader::reader_util;
use rucene::index::IndexReaderContext;
use rucene::search::conjunction_utils::ConjunctionUtils;
use rucene::search::{DocIdSetIterator, IndexSearcher, Query, ScoreMode, Scorer};

use crate::facets_collector::MatchingDocs;

/// Base class for facet counts. It allows for a query to be passed in to
/// filter the match set.
///
/// Equivalent to `org.apache.lucene.facet.FacetCountsWithFilterQuery`: the
/// state and helper its subclasses inherit.
#[derive(Debug, Clone)]
pub struct FacetCountsWithFilterQuery {
    /// Optional: if specified, we first test this Query to see whether the
    /// document should be checked for matching ranges.
    pub fast_match_query: Option<Arc<dyn Query>>,
}

/// A `Scorer`'s iterator as an owned `DocIdSetIterator`, for Java's
/// `s.iterator()` added to a conjunction.
pub(crate) struct ScorerIterator {
    pub(crate) scorer: Box<dyn Scorer>,
}

impl DocIdSetIterator for ScorerIterator {
    fn doc_id(&self) -> i32 {
        self.scorer
            .iterator_ref()
            .map(|it| it.doc_id())
            .unwrap_or_else(|| self.scorer.doc_id())
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.scorer.iterator().next_doc()
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.scorer.iterator().advance(target)
    }

    fn cost(&self) -> i64 {
        self.scorer.iterator_ref().map_or(0, |it| it.cost())
    }

    /// `scorer.iterator()` answers for itself.
    fn conjunction_parts(&mut self) -> rucene::search::conjunction_disi::ConjunctionParts {
        rucene::search::conjunction_disi::ConjunctionParts::of_scorer_iterator(&mut *self.scorer)
    }

    fn conjunction_part(
        &mut self,
        part: Option<usize>,
        op: rucene::search::conjunction_disi::ConjunctionOp<'_>,
    ) -> Result<i32> {
        rucene::search::conjunction_disi::ConjunctionParts::move_scorer_iterator(
            &mut *self.scorer,
            part,
            op,
        )
    }

    fn conjunction_confirm(&mut self, two_phase: usize) -> Result<bool> {
        rucene::search::conjunction_disi::ConjunctionParts::confirm_scorer_iterator(
            &mut *self.scorer,
            two_phase,
        )
    }
}

impl FacetCountsWithFilterQuery {
    /// Constructor.
    ///
    /// Equivalent to `FacetCountsWithFilterQuery(Query)`.
    pub fn new(fast_match_query: Option<Arc<dyn Query>>) -> Self {
        Self { fast_match_query }
    }

    /// Create a `DocIdSetIterator` from the provided `hits` that relies on
    /// `fastMatchQuery` if available for first-pass filtering; `None` for
    /// Java's `null` when no doc can match.
    ///
    /// Equivalent to `createIterator(MatchingDocs, DocIdSetIterator...)`;
    /// Java's `null` extra iterator is `None` in `iterators`.
    pub fn create_iterator(
        &self,
        hits: &MatchingDocs,
        iterators: Vec<Option<Box<dyn DocIdSetIterator>>>,
    ) -> Result<Option<Box<dyn DocIdSetIterator>>> {
        let mut all_iterators: Vec<Box<dyn DocIdSetIterator>> = Vec::new();
        for it in std::iter::once(hits.bits.iterator()?).chain(iterators) {
            match it {
                Some(it) => all_iterators.push(it),
                // if any of the iterators are null, there are no matching docs
                None => return Ok(None),
            }
        }

        if let Some(fast_match_query) = &self.fast_match_query {
            let top_level_context = reader_util::get_top_level_context(
                Arc::clone(&hits.context) as Arc<dyn IndexReaderContext>
            );
            let mut searcher = IndexSearcher::from_context(top_level_context, None)?;
            searcher.set_query_cache(None);
            let fast_match_weight = searcher.create_weight(
                searcher.rewrite(Arc::clone(fast_match_query))?,
                ScoreMode::COMPLETE_NO_SCORES,
                1.0,
            )?;
            let Some(s) = fast_match_weight.scorer(&hits.context)? else {
                // We can't match any docs if the fast match query doesn't
                // match anything
                return Ok(None);
            };
            all_iterators.push(Box::new(ScorerIterator { scorer: s }));
        }

        if all_iterators.len() == 1 {
            Ok(all_iterators.pop())
        } else {
            Ok(Some(
                ConjunctionUtils::intersect_iterators(all_iterators)?.into_doc_id_set_iterator(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rucene::document::{Document, Store, StringField};
    use rucene::index::directory_reader;
    use rucene::index::index_writer::IndexWriter;
    use rucene::index::index_writer_config::IndexWriterConfig;
    use rucene::index::{IndexReader, Term};
    use rucene::search::{BooleanQueryBuilder, Occur, TermQuery};
    use rucene::store::{ByteBuffersDirectory, Directory};
    use rucene::util::BytesRef;

    /// Java adds `s.iterator()` of the fast-match scorer to
    /// `ConjunctionUtils.intersectIterators`, which takes the clauses of a
    /// conjunction in its place; the wrapper must show both clauses, with
    /// their own costs.
    #[test]
    fn a_fast_match_conjunction_joins_with_each_clause() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let writer = IndexWriter::new(Arc::clone(&dir), IndexWriterConfig::new()).unwrap();
        for i in 0..100 {
            let mut doc = Document::new();
            for (term, step) in [("two", 2), ("five", 5)] {
                if i % step == 0 {
                    doc.add(StringField::new("f", term.to_string(), Store::NO).unwrap());
                }
            }
            writer.add_document(&doc).unwrap();
        }
        writer.commit().unwrap();
        writer.close().unwrap();
        let reader = directory_reader::open(dir).unwrap() as Arc<dyn IndexReader>;
        let mut searcher = IndexSearcher::new(Arc::clone(&reader)).unwrap();
        searcher.set_query_cache(None);
        let mut builder = BooleanQueryBuilder::new();
        for term in ["two", "five"] {
            let term = Term::new("f", BytesRef::from_char_sequence(term));
            builder
                .add(Arc::new(TermQuery::new(term)), Occur::FILTER)
                .unwrap();
        }
        let weight = searcher
            .create_weight(
                searcher.rewrite(Arc::new(builder.build())).unwrap(),
                ScoreMode::COMPLETE_NO_SCORES,
                1.0,
            )
            .unwrap();
        let context = reader.leaves().unwrap().remove(0);
        let mut iterator = ScorerIterator {
            scorer: weight.scorer(&context).unwrap().unwrap(),
        };
        let mut costs: Vec<i64> = iterator
            .conjunction_parts()
            .iterators
            .iter()
            .map(|part| part.cost)
            .collect();
        costs.sort_unstable();
        assert_eq!(costs, [20, 50]);

        let mut conjunction = ConjunctionUtils::intersect_iterators(vec![
            Box::new(rucene::search::doc_id_set_iterator::range(1, 45).unwrap()),
            Box::new(iterator),
        ])
        .unwrap()
        .into_doc_id_set_iterator();
        let mut docs = Vec::new();
        while conjunction.next_doc().unwrap() != rucene::search::NO_MORE_DOCS {
            docs.push(conjunction.doc_id());
        }
        assert_eq!(docs, [10, 20, 30, 40]);
    }
}
