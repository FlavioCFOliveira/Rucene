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

//! The errors of the analysis factories against Lucene 10.6.1
//! (`tests/fixtures/java-contracts/JavaContractsOracle.java`): every factory
//! of `lucene-core` and `lucene-analysis-common`, by name, given parameters it
//! does not know. `Unknown parameters: {…}` lists the arguments in the order
//! of a `java.util.HashMap`, which depends on the insertion order of keys that
//! share a bucket and on the capacity the map grew to.

mod analysis_oracle;

use std::path::Path;
use std::process::Command;

use analysis_oracle::jvm_fixture;
use rucene::analysis::factories::{
    char_filter_for_name, token_filter_for_name, tokenizer_for_name,
};
use rucene::util::java_collections::JavaHashMap;
use rucene_test_framework::util::java_exceptions::java_throwable;

fn oracle(mode: &str, argument: &str) -> Vec<String> {
    let jar = |artifact| jvm_fixture::jar(jvm_fixture::LUCENE_10_6_1, artifact);
    let class_path =
        std::env::join_paths([jar("lucene-core"), jar("lucene-analysis-common")]).expect("jars");
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/java-contracts/JavaContractsOracle.java");
    let output = jvm_fixture::launch(
        Command::new("java")
            .arg("-cp")
            .arg(class_path)
            .arg(source)
            .args([mode, argument]),
    )
    .output()
    .expect("a JDK 25 is required to run the oracle");
    assert!(
        output.status.success(),
        "JavaContractsOracle failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("UTF-8")
        .lines()
        .map(str::to_string)
        .collect()
}

/// `AaBB`, `BBAa`, `AaAa` and `BBBB` have one hash code.
const ARGUMENTS: &[&[&str]] = &[
    &["AaBB", "BBAa"],
    &["BBAa", "AaBB"],
    &["BBBB", "z", "AaAa", "b", "BBAa", "aa", "AaBB"],
    &["AaBB", "q", "BBAa", "y", "AaAa", "w", "BBBB", "r"],
    &[
        "k1", "AaAa", "k2", "k3", "BBBB", "k4", "k5", "k6", "AaBB", "k7", "k8", "k9", "BBAa",
        "k10", "k11",
    ],
];

#[test]
fn unknown_parameters_equal_lucene() {
    analysis_oracle::ensure_spi();
    let mut cases = Vec::new();
    for kind in ["tokenizer", "filter", "char"] {
        let names = oracle("names", kind);
        assert!(!names.is_empty());
        for name in names {
            for keys in ARGUMENTS {
                let mut case = vec![kind.to_string(), name.clone()];
                for (i, key) in keys.iter().enumerate() {
                    case.extend([(*key).to_string(), i.to_string()]);
                }
                cases.push(case);
            }
        }
    }
    let file = std::env::temp_dir().join(format!("rucene-factories-{}", std::process::id()));
    let text: Vec<String> = cases.iter().map(|c| c.join("\t")).collect();
    std::fs::write(&file, text.join("\n")).expect("write the cases");
    let answers = oracle("factories", &file.to_string_lossy());
    std::fs::remove_file(&file).expect("remove the cases");
    assert_eq!(answers.len(), cases.len());

    let unknown = answers
        .iter()
        .filter(|a| a.contains("Unknown parameters: {"))
        .count();
    assert!(unknown > cases.len() / 2, "{unknown} of {}", cases.len());
    let mut differences = Vec::new();
    for (case, java) in cases.iter().zip(&answers) {
        let mut args = JavaHashMap::from_iter(
            case[2..]
                .chunks(2)
                .map(|pair| (pair[0].clone(), pair[1].clone())),
        );
        let made = match case[0].as_str() {
            "tokenizer" => tokenizer_for_name(&case[1], &mut args).map(drop),
            "filter" => token_filter_for_name(&case[1], &mut args).map(drop),
            _ => char_filter_for_name(&case[1], &mut args).map(drop),
        };
        let rust = match made {
            Ok(()) => format!("OK {args}"),
            Err(e) => java_throwable(&e).to_string().replace('\n', "\\n"),
        };
        if rust != *java {
            differences.push(format!("{case:?}\n  java {java}\n  rust {rust}"));
        }
    }
    assert!(
        differences.is_empty(),
        "{} of {} cases differ from Lucene 10.6.1:\n{}",
        differences.len(),
        cases.len(),
        differences[..differences.len().min(30)].join("\n")
    );
}
