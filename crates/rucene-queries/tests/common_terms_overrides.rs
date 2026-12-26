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

//! The subclass hooks of `CommonTermsQuery` (rmp #841): each of the protected
//! methods `calcLowFreqMinimumNumberShouldMatch`,
//! `calcHighFreqMinimumNumberShouldMatch` and `buildQuery` is overridden, and
//! its effect is read from the rewritten query. `TestCommonTermsQuery` covers
//! `newTermQuery`.

use std::sync::Arc;

use rucene::document::{Document, Store, StringField};
use rucene::error::Result;
use rucene::index::{
    directory_reader, index_writer::IndexWriter, index_writer_config::IndexWriterConfig,
    IndexReader, Term, TermStates,
};
use rucene::search::{BooleanQuery, BoostQuery, IndexSearcher, MatchAllDocsQuery, Occur, Query};
use rucene::store::{ByteBuffersDirectory, Directory};
use rucene_queries::common_terms_query::{CommonTermsQuery, CommonTermsQueryOverrides};

/// Four documents: `a` and `b` are in every one, `x`, `y` and `z` in one.
fn searcher() -> IndexSearcher {
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let writer = IndexWriter::new(Arc::clone(&dir), IndexWriterConfig::new()).unwrap();
    for rare in ["x", "y", "z", "w"] {
        let mut document = Document::new();
        for term in ["a", "b", rare] {
            document.add(StringField::new("f", term.to_string(), Store::NO).unwrap());
        }
        writer.add_document(&document).unwrap();
    }
    writer.commit().unwrap();
    writer.close().unwrap();
    let reader = directory_reader::open(dir).unwrap();
    IndexSearcher::new(reader as Arc<dyn IndexReader>).unwrap()
}

/// What the subclass overrides.
#[derive(Clone, Copy, Debug, Default)]
struct Subclass {
    low: bool,
    high: bool,
    build: bool,
}

impl CommonTermsQueryOverrides for Subclass {
    fn java_class_name(&self) -> &'static str {
        "Subclass"
    }

    /// The number of clauses less the `super` value.
    fn calc_low_freq_minimum_number_should_match(
        &self,
        query: &CommonTermsQuery,
        num_optional: i32,
    ) -> i32 {
        let of_super = query.super_calc_low_freq_minimum_number_should_match(num_optional);
        if self.low {
            num_optional - of_super
        } else {
            of_super
        }
    }

    fn calc_high_freq_minimum_number_should_match(
        &self,
        query: &CommonTermsQuery,
        num_optional: i32,
    ) -> i32 {
        let of_super = query.super_calc_high_freq_minimum_number_should_match(num_optional);
        if self.high {
            num_optional + of_super
        } else {
            of_super
        }
    }

    fn build_query(
        &self,
        query: &CommonTermsQuery,
        max_doc: i32,
        context_array: &[Option<Arc<TermStates>>],
        query_terms: &[Term],
    ) -> Result<Arc<dyn Query>> {
        if self.build {
            assert_eq!(max_doc, 4);
            assert_eq!(context_array.len(), 5);
            assert_eq!(query_terms.len(), 5);
            return Ok(Arc::new(MatchAllDocsQuery::instance()));
        }
        query.super_build_query(max_doc, context_array, query_terms)
    }
}

/// `x y z` as low and `a b` as high frequency terms, with one low and one
/// high term to match.
fn query(overrides: Option<Subclass>) -> CommonTermsQuery {
    let (high, low) = (Occur::SHOULD, Occur::SHOULD);
    let mut query = match overrides {
        Some(overrides) => {
            CommonTermsQuery::with_overrides(high, low, 2.0, Arc::new(overrides)).unwrap()
        }
        None => CommonTermsQuery::new(high, low, 2.0).unwrap(),
    };
    for term in ["x", "y", "z", "a", "b"] {
        query.add(Term::from_text("f", term));
    }
    query.set_low_freq_minimum_number_should_match(1.0);
    query.set_high_freq_minimum_number_should_match(1.0);
    query
}

/// The minimum number of matches of the low- and of the high-frequency part of
/// the rewritten query.
fn minimums(query: &CommonTermsQuery) -> (i32, i32) {
    let rewritten = query.rewrite(&searcher()).unwrap().unwrap();
    let rewritten = rewritten.as_any().downcast_ref::<BooleanQuery>().unwrap();
    let minimum = |occur: Occur, clauses: usize| {
        let [part] = &rewritten.get_clauses(occur)[..] else {
            panic!("one {occur:?} clause in {rewritten:?}");
        };
        let part = part.as_any().downcast_ref::<BoostQuery>().unwrap();
        let part = part.get_query();
        let part = part.as_any().downcast_ref::<BooleanQuery>().unwrap();
        assert_eq!(part.clauses().len(), clauses);
        part.get_minimum_number_should_match()
    };
    (minimum(Occur::MUST, 3), minimum(Occur::SHOULD, 2))
}

#[test]
fn a_subclass_that_overrides_nothing_changes_nothing() {
    assert_eq!(minimums(&query(None)), (1, 1));
    assert_eq!(minimums(&query(Some(Subclass::default()))), (1, 1));
}

#[test]
fn the_low_frequency_minimum_is_overridden() {
    let query = query(Some(Subclass {
        low: true,
        ..Subclass::default()
    }));
    assert_eq!(minimums(&query), (2, 1));
    assert_eq!(query.calc_low_freq_minimum_number_should_match(9), 8);
}

#[test]
fn the_high_frequency_minimum_is_overridden() {
    let query = query(Some(Subclass {
        high: true,
        ..Subclass::default()
    }));
    assert_eq!(minimums(&query), (1, 3));
    assert_eq!(query.calc_high_freq_minimum_number_should_match(9), 10);
}

#[test]
fn the_query_built_is_overridden() {
    let query = query(Some(Subclass {
        build: true,
        ..Subclass::default()
    }));
    let rewritten = query.rewrite(&searcher()).unwrap().unwrap();
    assert!(rewritten.as_any().is::<MatchAllDocsQuery>());
}
