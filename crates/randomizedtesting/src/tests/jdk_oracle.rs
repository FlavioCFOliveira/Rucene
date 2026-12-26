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

//! The JDK types of `src/jdk/data/java_base_types.tsv`, the checks of
//! `Validation` that read them, and the decoders of `WriterOutputStream`,
//! against JDK 25 and randomizedtesting 2.9.2, which run
//! `tests/fixtures/java-contracts/RandomizedTestingContracts.java`.

use std::io::Write as _;
use std::path::Path;
use std::process::Command;

use crate::jdk::reflect::{jdk_class, Method};
use crate::randomized_runner::try_run;
use crate::validation::Validation;
use crate::{CharWriter, Charset, WriterOutputStream};

#[path = "../../../../tests/jvm_fixture/mod.rs"]
mod jvm_fixture;

const TYPES: &str = include_str!("../jdk/data/java_base_types.tsv");

/// Runs a mode of the oracle over `cases`, and answers its lines.
fn oracle(mode: &str, cases: &[String]) -> Vec<String> {
    let file = std::env::temp_dir().join(format!("rucene-rt-{mode}-{}", std::process::id()));
    std::fs::write(&file, cases.join("\n")).expect("write the cases");
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/java-contracts/RandomizedTestingContracts.java");
    let output = jvm_fixture::launch(
        Command::new("java")
            .arg("-cp")
            .arg(jvm_fixture::jar(
                jvm_fixture::LUCENE_10_6_1,
                "randomizedtesting-runner",
            ))
            .arg(source)
            .arg(mode)
            .arg(&file),
    )
    .output()
    .expect("a JDK 25 is required to run the oracle");
    std::fs::remove_file(&file).expect("remove the cases");
    assert!(
        output.status.success(),
        "RandomizedTestingContracts failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).expect("the oracle prints ASCII");
    let mut lines = text.lines().map(str::to_string);
    assert_eq!(lines.next().as_deref(), Some("25"), "the oracle is JDK 25");
    lines.collect()
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, bound: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % bound as u64) as usize
    }
}

/// The table holds what a running JDK 25 answers by reflection, line by line.
#[test]
fn the_type_table_equals_the_running_jdk() {
    assert_eq!(oracle("types", &[]), TYPES.lines().collect::<Vec<_>>());
}

/// `isAssignableFrom` between every type and its supertypes and random pairs,
/// most of them among the types others extend.
#[test]
fn assignability_equals_the_running_jdk() {
    let rows: Vec<Vec<&str>> = TYPES.lines().map(|l| l.split('\t').collect()).collect();
    let mut supertypes: Vec<&str> = rows
        .iter()
        .flat_map(|r| r[3].split(',').chain([r[2]]))
        // Some supertypes are outside `java.`, which the table covers.
        .filter(|name| name.starts_with("java."))
        .collect();
    supertypes.sort_unstable();
    supertypes.dedup();
    let mut rng = Rng(24);
    let mut cases = Vec::new();
    for row in &rows {
        cases.push(format!("java.lang.Object\t{}", row[0]));
        cases.push(format!("java.lang.Iterable\t{}", row[0]));
        for _ in 0..8 {
            let to = supertypes[rng.below(supertypes.len())];
            cases.push(format!("{to}\t{}", row[0]));
        }
        for to in row[3]
            .split(',')
            .chain([row[2]])
            .filter(|n| n.starts_with("java."))
        {
            cases.push(format!("{to}\t{}", row[0]));
            cases.push(format!("{}\t{to}", row[0]));
        }
    }
    let answers = oracle("assignable", &cases);
    assert_eq!(answers.len(), cases.len());
    let differences: Vec<String> = cases
        .iter()
        .zip(&answers)
        .filter_map(|(case, java)| {
            let (to, from) = case.split_once('\t').expect("a pair");
            let [to, from] = [to, from].map(|n| jdk_class(n).expect("a type of the table"));
            let rust = to.is_assignable_from(&from).to_string();
            (rust != *java).then(|| format!("{case}: java {java}, rust {rust}"))
        })
        .collect();
    assert!(
        differences.is_empty(),
        "{} of {} pairs differ:\n{}",
        differences.len(),
        cases.len(),
        differences[..differences.len().min(40)].join("\n")
    );
}

/// The return-type and parameter-count checks and their messages.
#[test]
fn validation_messages_equal_java() {
    let check = |f: &dyn Fn()| match try_run(f) {
        Ok(()) => "OK".to_string(),
        Err(t) => t.to_string(),
    };
    let mut rust: Vec<String> = [
        "java.util.List<java.lang.Object[]>",
        "java.lang.Object[]",
        "java.lang.Object",
        "java.nio.file.Path",
        "java.util.ArrayDeque<java.lang.Object[]>",
        "java.util.Map<java.lang.String, java.lang.Object>",
        "int",
    ]
    .iter()
    .map(|returned| {
        let m = Method::new("m").returns(*returned);
        check(&|| {
            Validation::check_method(&m)
                .described_as("D")
                .has_return_type("java.lang.Iterable");
        })
    })
    .collect();
    let m = Method::new("parameters").params(&[
        "int",
        "java.lang.String",
        "java.lang.Runnable",
        "long[]",
        "java.lang.String[][]",
        "java.util.List",
        "java.lang.Thread$State",
    ]);
    for count in [0, 7] {
        rust.push(check(&|| {
            Validation::check_method(&m)
                .described_as("D")
                .has_args_count(count);
        }));
    }
    assert_eq!(rust, oracle("validation", &[]));
}

/// A writer that keeps the units: a UTF-32 decoder passes surrogates on.
struct Units(Vec<u16>);

impl CharWriter for Units {
    fn write_chars(&mut self, cbuf: &[u16]) -> std::io::Result<()> {
        self.0.extend_from_slice(cbuf);
        Ok(())
    }

    fn flush_chars(&mut self) -> std::io::Result<()> {
        Ok(())
    }

    fn close_chars(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

const CHARSETS: &[(&str, Charset)] = &[
    ("UTF-8", Charset::Utf8),
    ("ISO-8859-1", Charset::Iso8859_1),
    ("US-ASCII", Charset::UsAscii),
    ("UTF-16", Charset::Utf16),
    ("UTF-16BE", Charset::Utf16Be),
    ("UTF-16LE", Charset::Utf16Le),
    ("UTF-32", Charset::Utf32),
    ("UTF-32BE", Charset::Utf32Be),
    ("UTF-32LE", Charset::Utf32Le),
];

/// Every charset over fixed inputs (byte order marks at the start and later,
/// unpaired and swapped surrogates, truncated ends) and random ones, whole
/// and split between writes at any byte.
#[test]
fn decoders_equal_java() {
    const FIXED: &[&str] = &[
        "",
        "00",
        "FEFF0041FEFF",
        "FFFE4100FEFF",
        "0041FFFE0042",
        "FEFFFEFF0041",
        "FFFEFFFE4100",
        "0041D83D0041DE000042",
        "D83DDE00D83D",
        "D83DDE",
        "D83DD83DDE00",
        "DE000041",
        "FFFE3DD800DE3DD84100",
        "0000FEFF000000410000FEFF",
        "FFFE000041000000",
        "0000D8000000DE000001F6000011000000000042",
        "FFFFFFFF00000041",
        "EFBBBF41EFBBBF42",
        "EDA0BDEDB88041",
        "F09F9880F09F98",
        "C080E08080F4908080FF41",
    ];
    const PIECES: &[&str] = &[
        "41", "00", "0041", "4100", "FEFF", "FFFE", "D83D", "DE00", "3DD8", "00DE", "00000041",
        "41000000", "0001F600", "00F60100", "0000FEFF", "FFFE0000", "00110000", "0000D83D",
        "3DD80000", "C3A9", "E282AC", "F09F9880", "EFBBBF", "EDA080", "F0", "E2", "80", "FF",
    ];
    let mut rng = Rng(25);
    let mut cases = Vec::new();
    for &(name, charset) in CHARSETS {
        for i in 0..FIXED.len() + 600 {
            let hex = match FIXED.get(i) {
                Some(fixed) => (*fixed).to_string(),
                None => {
                    // Some inputs outgrow the 128-byte input buffer.
                    let pieces = 1 + rng.below(if i % 10 == 0 { 120 } else { 9 });
                    (0..pieces)
                        .map(|_| PIECES[rng.below(PIECES.len())])
                        .collect()
                }
            };
            for split in [0, 2, 5] {
                let mut parts = String::new();
                for (at, byte) in hex.as_bytes().chunks(2).enumerate() {
                    if at > 0 && split > 0 && rng.below(split) == 0 {
                        parts.push(',');
                    }
                    parts.push_str(std::str::from_utf8(byte).expect("hex digits"));
                }
                let buffer = [2, 3, 1024][rng.below(3)];
                let immediate = rng.below(2) == 0;
                cases.push((charset, format!("{name}\t{buffer}\t{immediate}\t{parts}")));
            }
        }
    }
    let lines: Vec<String> = cases.iter().map(|(_, line)| line.clone()).collect();
    let answers = oracle("decode", &lines);
    assert_eq!(answers.len(), cases.len());
    let mut differences = Vec::new();
    for ((charset, line), java) in cases.iter().zip(&answers) {
        let f: Vec<&str> = line.split('\t').collect();
        let mut out = WriterOutputStream::with_options(
            Units(Vec::new()),
            *charset,
            f[1].parse().expect("a size"),
            f[2] == "true",
        );
        for part in f[3].split(',') {
            let bytes: Vec<u8> = (0..part.len() / 2)
                .map(|i| u8::from_str_radix(&part[2 * i..2 * i + 2], 16).expect("hex"))
                .collect();
            out.write_all(&bytes).expect("a string writer");
        }
        out.close().expect("a string writer");
        let rust: String = out
            .writer()
            .0
            .iter()
            .map(|unit| format!("{unit:04X}"))
            .collect();
        if rust != *java {
            differences.push(format!("{line}\n  java {java}\n  rust {rust}"));
        }
    }
    assert!(
        differences.is_empty(),
        "{} of {} inputs differ:\n{}",
        differences.len(),
        cases.len(),
        differences[..differences.len().min(30)].join("\n")
    );
}
