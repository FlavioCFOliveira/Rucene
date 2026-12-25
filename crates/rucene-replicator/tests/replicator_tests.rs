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

//! Port of the test classes of Lucene 10.6.1 `lucene/replicator/src/test`,
//! each run as a suite by the ported runner.
//!
//! The three suites of the module live in this one target because the parent
//! tests start each child node as this same test binary, running
//! `test_simple_server` alone (see `nrt::java_process`).

#[path = "../../rucene-test-framework/tests/core_support/mod.rs"]
mod core_support;

#[path = "../../../tests/sprint17_oracle/mod.rs"]
mod sprint17_oracle;

mod nrt {
    pub mod cluster;
    pub mod connection;
    pub mod cross_engine;
    pub mod java_lang;
    pub mod java_net;
    pub mod java_process;
    pub mod java_util;
    pub mod jobs;
    pub mod multi_host;
    pub mod node_process;
    pub mod simple_copy_job;
    pub mod simple_primary_node;
    pub mod simple_replica_node;
    pub mod simple_trans_log;
    pub mod test_nrt_replication;
    pub mod test_simple_server;
    pub mod test_stress_nrt_replication;
    pub mod thread_pumper;
}

use core_support::run;

macro_rules! suites {
    ($($name:ident => $path:path),* $(,)?) => {
        $(
            #[test]
            fn $name() {
                run($path);
            }
        )*
    };
}

suites! {
    // The parents start the child by this exact name
    // (`nrt::java_process::CHILD_TEST`).
    test_simple_server => nrt::test_simple_server::class_def,
    test_nrt_replication => nrt::test_nrt_replication::class_def,
    test_stress_nrt_replication => nrt::test_stress_nrt_replication::class_def,
    // Not in Lucene: rmp #799 and #802.
    cross_engine_replication => nrt::cross_engine::class_def,
    multi_host_replication => nrt::multi_host::class_def,
}
