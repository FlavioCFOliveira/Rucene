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

//! The consumers of a token stream in `lucene/core` close it when it fails.

mod failing_analyzer;

use std::sync::Arc;

use failing_analyzer::check_analyzer;
use rucene::analysis::Analyzer;
use rucene::codecs::{register_codec, Lucene104Codec};
use rucene::document::{Document, Store, TextField};
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::store::ByteBuffersDirectory;
use rucene::util::query_builder::{QueryBuilder, QueryBuilderOps};

/// `IndexingChain.java:1917`.
#[test]
fn the_indexing_chain_closes_the_stream() {
    // An error means that the codec is registered already.
    let _ = register_codec("Lucene104", Lucene104Codec::new());
    check_analyzer("IndexWriter.addDocument", |analyzer| {
        let writer = IndexWriter::new(
            Arc::new(ByteBuffersDirectory::new()),
            IndexWriterConfig::with_analyzer(Some(analyzer)),
        )?;
        let mut doc = Document::new();
        doc.add(TextField::new("f", "text".to_string(), Store::NO)?);
        writer.add_document(&doc).map(drop)
    });
}

/// `QueryBuilder.java:300-307`.
#[test]
fn the_query_builder_closes_the_stream() {
    check_analyzer("QueryBuilder.createBooleanQuery", |analyzer| {
        QueryBuilder::new(Some(analyzer))
            .create_boolean_query(Some("f"), "text")
            .map(drop)
    });
}

/// `Analyzer.java:236-261`.
#[test]
fn the_normalization_closes_the_stream() {
    check_analyzer("Analyzer.normalize", |analyzer| {
        Analyzer::normalize(analyzer.as_ref(), "f", "text").map(drop)
    });
}
