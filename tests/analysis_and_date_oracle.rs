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

//! What [`DateTools::string_to_time`] reads (rmp #831), what
//! [`Tokenizer`]'s `close` does when its reader fails to close (rmp #833),
//! what a closed [`StringCharReader`] answers (rmp #834), and what
//! [`AttributeImpl::copy_to`] does with a target of another class (rmp #836),
//! each compared with Lucene 10.6.1
//! (`tests/fixtures/sprint25-oracle/AnalysisAndDateOracle.java`, which prints
//! the same lines).

mod jvm_fixture;

use std::any::Any;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use rucene::analysis::tokenattributes::{
    BytesTermAttribute, BytesTermAttributeImpl, CharTermAttribute, CharTermAttributeImpl,
    FlagsAttribute, FlagsAttributeImpl, KeywordAttribute, KeywordAttributeImpl, OffsetAttribute,
    OffsetAttributeImpl, PackedTokenAttributeImpl, PayloadAttribute, PayloadAttributeImpl,
    PositionIncrementAttribute, PositionIncrementAttributeImpl, PositionLengthAttribute,
    PositionLengthAttributeImpl, SentenceAttribute, SentenceAttributeImpl, TermFrequencyAttribute,
    TermFrequencyAttributeImpl, TypeAttribute, TypeAttributeImpl,
};
use rucene::analysis::{CharReader, StringCharReader, TokenStream, Tokenizer, TokenizerLogic};
use rucene::document::DateTools;
use rucene::error::{LuceneError, Result};
use rucene::search::{
    AutomatonAttributeImpl, BoostAttribute, BoostAttributeImpl, MaxNonCompetitiveBoostAttribute,
    MaxNonCompetitiveBoostAttributeImpl,
};
use rucene::store::java_nio_file::{io_exception, throw_unchecked};
use rucene::util::attribute::{AttributeImpl, AttributeSource};
use rucene::util::BytesRef;
use rucene_test_framework::util::java_exceptions::java_throwable;

/// The lines one mode of the Java oracle prints.
fn oracle(mode: &str) -> Vec<String> {
    let output = jvm_fixture::launch(
        Command::new("java")
            .arg("-ea")
            .arg("-cp")
            .arg(jvm_fixture::jar(jvm_fixture::LUCENE_10_6_1, "lucene-core"))
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/sprint25-oracle/AnalysisAndDateOracle.java"),
            )
            .arg(mode),
    )
    .output()
    .expect("a JDK 25 is required to run the oracle");
    assert!(
        output.status.success(),
        "AnalysisAndDateOracle {mode} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("UTF-8")
        .lines()
        .map(str::to_string)
        .collect()
}

/// The text of a panic that carries a Java exception.
fn panic_text(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<String>()
        .expect("the exception as a string")
        .clone()
}

// ---------------------------------------------------------------------------
// DateTools.stringToTime
// ---------------------------------------------------------------------------

/// The oracle parses the same 45 texts and 200 random ones at each length a
/// resolution has, and texts of other lengths.
#[test]
fn string_to_time_parses_as_leniently_as_java() {
    let lines = oracle("dates");
    assert!(lines.len() > 7 * 245, "{} lines", lines.len());
    let mut differences = Vec::new();
    for line in &lines {
        let (escaped, expected) = line.split_once(' ').expect("a text and its result");
        let units: Vec<u16> = escaped
            .as_bytes()
            .chunks(4)
            .map(|unit| u16::from_str_radix(std::str::from_utf8(unit).unwrap(), 16).unwrap())
            .collect();
        let date = String::from_utf16(&units).unwrap();
        let actual = match DateTools::string_to_time(&date) {
            Ok(millis) => millis.to_string(),
            Err(error) => {
                assert_eq!(
                    java_throwable(&error).to_string(),
                    format!("java.text.ParseException: Input is not a valid date string: {date}")
                );
                "ParseException".to_string()
            }
        };
        if actual != expected {
            differences.push(format!("{date:?}: Java {expected}, got {actual}"));
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

// ---------------------------------------------------------------------------
// Tokenizer.close()
// ---------------------------------------------------------------------------

/// The lines a scenario prints, shared with its hooks.
#[derive(Clone, Debug, Default)]
struct Log(Arc<Mutex<Vec<String>>>);

impl Log {
    fn line(&self, line: impl Into<String>) {
        self.0.lock().unwrap().push(line.into());
    }

    fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    /// Runs one step and reports its outcome.
    fn step(&self, name: &str, step: impl FnOnce() -> Result<()>) {
        self.line(name);
        self.line(match catch_unwind(AssertUnwindSafe(step)) {
            Ok(Ok(())) => "  ok".to_string(),
            Ok(Err(error)) => format!("  {}", java_throwable(&error)),
            Err(payload) => format!("  {}", panic_text(&*payload)),
        });
    }
}

/// A reader whose first `failures` closes fail, with an unchecked exception,
/// raised as a panic, when `unchecked`.
#[derive(Debug)]
struct FailingReader {
    log: Log,
    failures: usize,
    unchecked: bool,
}

impl CharReader for FailingReader {
    fn read(&mut self, _buf: &mut [u16]) -> Result<usize> {
        Ok(0)
    }

    fn close(&mut self) -> Result<()> {
        self.log.line("  reader close");
        if self.failures == 0 {
            return Ok(());
        }
        self.failures -= 1;
        if self.unchecked {
            throw_unchecked("java.lang.IllegalStateException", Some("close failed"));
        }
        Err(LuceneError::from(io_exception("close failed")))
    }
}

/// A tokenizer whose `close()` has code after `super.close()` and a `finally`.
#[derive(Debug)]
struct ClosingLogic(Log);

impl TokenizerLogic for ClosingLogic {
    fn increment_token(
        &mut self,
        _source: &mut AttributeSource,
        reader: &mut dyn CharReader,
    ) -> Result<bool> {
        Ok(reader.read(&mut [0u16; 1])? != 0)
    }

    fn close(&mut self, _reader: &mut dyn CharReader) -> Result<()> {
        self.0.line("  after super.close()");
        Ok(())
    }

    fn close_finally(&mut self) {
        self.0.line("  finally");
    }
}

#[test]
fn a_tokenizer_whose_reader_fails_to_close_keeps_it() {
    let log = Log::default();
    for unchecked in [false, true] {
        let mut tokenizer = Tokenizer::new(ClosingLogic(log.clone()));
        let reader = |failures| {
            Box::new(FailingReader {
                log: log.clone(),
                failures,
                unchecked,
            })
        };
        log.step("close without a reader", || tokenizer.close());
        log.step("setReader", || tokenizer.set_reader(reader(2)));
        log.step("reset", || tokenizer.reset());
        log.step("incrementToken", || tokenizer.increment_token().map(drop));
        for _ in 0..2 {
            log.step("close", || tokenizer.close());
            log.step("setReader", || tokenizer.set_reader(reader(0)));
            log.step("incrementToken", || tokenizer.increment_token().map(drop));
        }
        log.step("close", || tokenizer.close());
        log.step("close", || tokenizer.close());
        log.step("incrementToken", || tokenizer.increment_token().map(drop));
        log.step("setReader", || tokenizer.set_reader(reader(0)));
    }
    assert_eq!(log.lines(), oracle("close"));
}

// ---------------------------------------------------------------------------
// StringReader
// ---------------------------------------------------------------------------

#[test]
fn a_closed_string_reader_answers_as_the_jdk() {
    let log = Log::default();
    let mut reader = StringCharReader::new("ab");
    let mut buf = [0u16; 1];
    log.step("read", || {
        log.line(format!("  {}", reader.read(&mut buf)?));
        Ok(())
    });
    log.step("close", || reader.close());
    for _ in 0..2 {
        log.step("read", || reader.read(&mut buf).map(drop));
        log.step("read nothing", || reader.read(&mut []).map(drop));
        log.step("ready", || reader.ready().map(drop));
        log.step("reset", || reader.reset());
        log.step("markSupported", || {
            log.line(format!("  {}", reader.mark_supported()));
            Ok(())
        });
        log.step("close", || reader.close());
    }
    assert_eq!(log.lines(), oracle("reader"));
}

// ---------------------------------------------------------------------------
// AttributeImpl.copyTo
// ---------------------------------------------------------------------------

/// Each attribute class of the oracle in its order: a new one, and one with
/// the oracle's values.
fn attribute_classes() -> Vec<(Box<dyn AttributeImpl>, Box<dyn AttributeImpl>)> {
    fn class<A: AttributeImpl + Default>(
        fill: impl FnOnce(&mut A),
    ) -> (Box<dyn AttributeImpl>, Box<dyn AttributeImpl>) {
        let mut filled = A::default();
        fill(&mut filled);
        (Box::new(A::default()), Box::new(filled))
    }
    vec![
        class::<PackedTokenAttributeImpl>(|a| {
            a.append_string(Some("abc"));
            a.set_offset(1, 4);
            a.set_position_increment(2);
            a.set_position_length(3);
            a.set_type("T".to_string());
            a.set_term_frequency(5);
        }),
        class::<CharTermAttributeImpl>(|a| a.append_string(Some("xyz"))),
        class::<OffsetAttributeImpl>(|a| a.set_offset(6, 8)),
        class::<PositionIncrementAttributeImpl>(|a| a.set_position_increment(9)),
        class::<PositionLengthAttributeImpl>(|a| a.set_position_length(10)),
        class::<TypeAttributeImpl>(|a| a.set_type("U".to_string())),
        class::<TermFrequencyAttributeImpl>(|a| a.set_term_frequency(11)),
        class::<KeywordAttributeImpl>(|a| a.set_keyword(true)),
        class::<FlagsAttributeImpl>(|a| a.set_flags(12)),
        class::<PayloadAttributeImpl>(|a| a.set_payload(Some(BytesRef::new(vec![1, 2])))),
        class::<BytesTermAttributeImpl>(|a| a.set_bytes_ref(BytesRef::new(vec![3]))),
        class::<SentenceAttributeImpl>(|a| a.set_sentence_index(13)),
        class::<BoostAttributeImpl>(|a| a.set_boost(2.5)),
        class::<MaxNonCompetitiveBoostAttributeImpl>(|a| {
            a.set_max_non_competitive_boost(1.5);
            a.set_competitive_term(Some(BytesRef::new(b"q".to_vec())));
        }),
    ]
}

/// Every pair of source and target class: the values arrive through the
/// interfaces the target implements, up to the first one it lacks.
#[test]
fn copy_to_casts_the_target_as_java_does() {
    let classes = attribute_classes();
    let mut lines = Vec::new();
    for (source, (_, filled)) in classes.iter().enumerate() {
        for (target, (new, _)) in classes.iter().enumerate() {
            let mut to = new.clone_box();
            let result = match catch_unwind(AssertUnwindSafe(|| filled.copy_to(&mut *to))) {
                Ok(()) => "copied".to_string(),
                Err(payload) => {
                    let text = panic_text(&*payload);
                    let message = text
                        .strip_prefix("java.lang.ClassCastException: class ")
                        .unwrap_or_else(|| panic!("unexpected exception {text}"));
                    let (_, cast) = message
                        .split_once(" cannot be cast to class ")
                        .expect("the message of the cast");
                    let interface = cast.split(' ').next().unwrap();
                    format!("ClassCastException {interface}")
                }
            };
            lines.push(format!(
                "{source} {target} {result} {}",
                to.reflect_as_string(true)
            ));
        }
    }
    assert_eq!(lines, oracle("copy"));
}

/// `FuzzyTermsEnum.AutomatonAttributeImpl` supports neither `copyTo` nor
/// `reflectWith` (`FuzzyTermsEnum.java:406-414`); the class is private in
/// Java, so no oracle can call it.
#[test]
fn the_automaton_attribute_is_neither_copied_nor_reflected() {
    let attribute = AutomatonAttributeImpl::new();
    let copied = catch_unwind(AssertUnwindSafe(|| {
        attribute.copy_to(&mut AutomatonAttributeImpl::new());
    }));
    let reflected = catch_unwind(AssertUnwindSafe(|| attribute.reflect_as_string(true)));
    for payload in [copied.unwrap_err(), reflected.unwrap_err()] {
        assert_eq!(
            panic_text(&*payload),
            "java.lang.UnsupportedOperationException"
        );
    }
}
