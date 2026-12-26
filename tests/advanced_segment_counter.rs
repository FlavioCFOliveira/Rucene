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

//! `IndexWriter::advance_segment_infos_counter` raises the counter that names
//! segments, and nothing sets it back: `advanceSegmentInfosCounter`,
//! `getSegmentInfosCounter` and `newSegmentName` work on one field in Lucene
//! (`IndexWriter.java:1439-1451, 2181-2194`). The expected names and counters
//! are those Lucene 10.6.1 gives for the same calls.

use std::sync::Arc;

use rucene::document::Document;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::LogMergePolicy;
use rucene::index::merge_scheduler::SerialMergeScheduler;
use rucene::index::SegmentInfos;
use rucene::store::{ByteBuffersDirectory, Directory};

/// The names of the writer's segments and its counter.
fn state(writer: &IndexWriter) -> (Vec<String>, i64) {
    let infos = writer.clone_segment_infos().unwrap();
    let names = infos.iter().map(|info| info.info.name.clone()).collect();
    (names, writer.get_segment_infos_counter().unwrap())
}

#[test]
fn segments_are_named_from_the_advanced_counter() {
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let config = IndexWriterConfig::with_analyzer(None);
    config
        .set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))
        .unwrap();
    config
        .set_merge_policy(Some(Arc::new(LogMergePolicy::by_doc_count())))
        .unwrap();
    let writer = IndexWriter::new(Arc::clone(&dir), config).unwrap();
    let names = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();

    writer.add_document(&Document::new()).unwrap();
    writer.flush().unwrap();
    assert_eq!(state(&writer), (names(&["_0"]), 1));

    writer.advance_segment_infos_counter(1000).unwrap();
    assert_eq!(state(&writer), (names(&["_0"]), 1000));
    writer.add_document(&Document::new()).unwrap();
    writer.flush().unwrap();
    assert_eq!(state(&writer), (names(&["_0", "_rs"]), 1001));

    // A lower value changes nothing.
    writer.advance_segment_infos_counter(10).unwrap();
    assert_eq!(state(&writer).1, 1001);

    writer.force_merge(1).unwrap();
    assert_eq!(state(&writer), (names(&["_rt"]), 1002));
    writer.close().unwrap();
    assert_eq!(SegmentInfos::read_latest_commit(dir).unwrap().counter, 1002);
}
