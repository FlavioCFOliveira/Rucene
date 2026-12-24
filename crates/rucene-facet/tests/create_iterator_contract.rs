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

//! `FacetCountsWithFilterQuery.createIterator` answers `null` when a segment's
//! hits have no iterator, as an empty `RoaringDocIdSet` gives none, or when an
//! extra iterator is `null` (`FacetCountsWithFilterQuery.java:62-73` of Lucene
//! 10.6.1).

use std::sync::Arc;

use rucene::document::Document;
use rucene::error::Result;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::{directory_reader, IndexReader};
use rucene::search::doc_id_set_iterator::range;
use rucene::store::{ByteBuffersDirectory, Directory};
use rucene::util::RoaringDocIdSet;
use rucene_facet::facet_counts_with_filter_query::FacetCountsWithFilterQuery;
use rucene_facet::facets_collector::MatchingDocs;

#[test]
fn a_missing_iterator_matches_nothing() -> Result<()> {
    let directory: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let config = IndexWriterConfig::new();
    let writer = IndexWriter::new(Arc::clone(&directory), config)?;
    for _ in 0..3 {
        writer.add_document(&Document::new())?;
    }
    writer.close()?;
    let reader: Arc<dyn IndexReader> = directory_reader::open(directory)?;
    let leaf = reader.leaves()?.remove(0);
    let hits = |docs: &[usize]| -> Result<MatchingDocs> {
        let mut builder = RoaringDocIdSet::builder(3);
        for &doc in docs {
            builder.add(doc)?;
        }
        Ok(MatchingDocs::new(
            Arc::clone(&leaf),
            Arc::new(builder.build()),
            docs.len() as i32,
            None,
        ))
    };
    let counts = FacetCountsWithFilterQuery::new(None);
    assert!(counts.create_iterator(&hits(&[])?, Vec::new())?.is_none());
    assert!(counts
        .create_iterator(&hits(&[])?, vec![Some(Box::new(range(0, 3)?))])?
        .is_none());
    assert!(counts.create_iterator(&hits(&[1])?, vec![None])?.is_none());
    let mut found = counts
        .create_iterator(&hits(&[1])?, vec![Some(Box::new(range(0, 3)?))])?
        .expect("document 1");
    assert_eq!(found.next_doc()?, 1);
    Ok(())
}
