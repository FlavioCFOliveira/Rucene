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

//! The consumers of a token stream in `lucene/queries` close it when it fails.

#[path = "../../../tests/failing_analyzer/mod.rs"]
mod failing_analyzer;

use std::sync::Arc;

use failing_analyzer::check_analyzer;
use rucene::analysis::StringCharReader;
use rucene::index::{IndexReader, MultiReader};
use rucene_queries::intervals::intervals::Intervals;
use rucene_queries::mlt::more_like_this::MoreLikeThis;

/// `Intervals.java:91-97`.
#[test]
fn the_intervals_source_closes_the_stream() {
    check_analyzer("Intervals.analyzedText", |analyzer| {
        Intervals::analyzed_text("text", analyzer.as_ref(), "f", 0, true).map(drop)
    });
}

/// `MoreLikeThis.addTermFrequencies(Reader, Map, String)`.
#[test]
fn more_like_this_closes_the_stream() {
    check_analyzer("MoreLikeThis.like", |analyzer| {
        let reader: Arc<dyn IndexReader> = Arc::new(MultiReader::new(Vec::new(), true)?);
        let mut mlt = MoreLikeThis::new(reader);
        mlt.set_analyzer(Some(analyzer));
        mlt.like_readers("f", vec![Box::new(StringCharReader::new("text"))])
            .map(drop)
    });
}
