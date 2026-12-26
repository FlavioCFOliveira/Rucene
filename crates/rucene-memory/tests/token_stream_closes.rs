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

//! `MemoryIndex.storeTerms` closes the token stream when it fails
//! (`MemoryIndex.java:945`).

#[path = "../../../tests/failing_analyzer/mod.rs"]
mod failing_analyzer;

use failing_analyzer::check_stream;
use rucene_memory::memory_index::MemoryIndex;

#[test]
fn the_memory_index_closes_the_stream() {
    check_stream("MemoryIndex.addField", |mut stream| {
        MemoryIndex::new().add_field_token_stream("f", &mut stream)
    });
}
