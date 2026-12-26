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

//! The highlighter closes the token stream when it fails
//! (`Highlighter.java:308-318`).

#[path = "../../../tests/failing_analyzer/mod.rs"]
mod failing_analyzer;

use failing_analyzer::check_stream;
use rucene::index::Term;
use rucene::search::TermQuery;
use rucene::util::BytesRef;
use rucene_highlighter::highlight::highlighter::Highlighter;
use rucene_highlighter::highlight::query_term_scorer::QueryTermScorer;

#[test]
fn the_highlighter_closes_the_stream() {
    check_stream("Highlighter.getBestTextFragments", |stream| {
        let query = TermQuery::new(Term::new("f", BytesRef::new(b"text".to_vec())));
        Highlighter::new(Box::new(QueryTermScorer::new(&query)))
            .get_best_text_fragments(Box::new(stream), "text", true, 1)
            .map(drop)
    });
}
