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

//! `FuzzyLikeThisQuery` closes the token stream when it fails.

#[path = "../../../tests/failing_analyzer/mod.rs"]
mod failing_analyzer;

use std::sync::Arc;

use failing_analyzer::check_analyzer;
use rucene::codecs::{register_codec, Lucene104Codec};
use rucene::document::{Document, Store, StringField};
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::search::{IndexSearcher, Query};
use rucene::store::{ByteBuffersDirectory, Directory};
use rucene_sandbox::queries::fuzzy_like_this_query::FuzzyLikeThisQuery;

#[test]
fn the_fuzzy_like_this_query_closes_the_stream() {
    // An error means that the codec is registered already.
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let writer = IndexWriter::new(Arc::clone(&dir), IndexWriterConfig::new()).unwrap();
    let mut doc = Document::new();
    doc.add(StringField::new("f", "text".to_string(), Store::NO).unwrap());
    writer.add_document(&doc).unwrap();
    writer.close().unwrap();
    let searcher = IndexSearcher::new(directory_reader::open(dir).unwrap()).unwrap();

    check_analyzer("FuzzyLikeThisQuery.rewrite", |analyzer| {
        let mut query = FuzzyLikeThisQuery::new(10, Some(analyzer));
        query.add_terms(Some("text".to_string()), Some("f".to_string()), 1.0, 0)?;
        query.rewrite(&searcher).map(drop)
    });
}
