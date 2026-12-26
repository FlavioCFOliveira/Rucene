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

//! An analyzer whose token stream fails on its first token, with an error or
//! with a panic (the port's form of an unchecked throwable), and counts how
//! often it is closed: Java closes a token stream in a try-with-resources or a
//! `finally`, whatever its consumer or the stream itself throws.

#![allow(dead_code)]

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use rucene::analysis::tokenattributes::PackedTokenAttributeImpl;
use rucene::analysis::{
    default_token_attribute_factory, Analyzer, AnalyzerState, GlobalReuseStrategy, TokenStream,
    TokenStreamComponents,
};
use rucene::error::{LuceneError, Result};
use rucene::util::atomic_ref_cell::AtomicRefCell;
use rucene::util::attribute::AttributeSource;

/// A token stream that fails on its first token.
pub struct FailingStream {
    attributes: AttributeSource,
    panics: bool,
    closed: Arc<AtomicUsize>,
}

impl FailingStream {
    pub fn new(panics: bool, closed: &Arc<AtomicUsize>) -> Self {
        // Without a term attribute `QueryBuilder` and `IntervalBuilder` return
        // before they read a token (`QueryBuilder.java:304-306`).
        let mut attributes = AttributeSource::new_with_factory(default_token_attribute_factory());
        attributes
            .add_attribute::<PackedTokenAttributeImpl>()
            .expect("the default factory creates it");
        Self {
            attributes,
            panics,
            closed: Arc::clone(closed),
        }
    }
}

impl std::fmt::Debug for FailingStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FailingStream")
    }
}

impl TokenStream for FailingStream {
    fn increment_token(&mut self) -> Result<bool> {
        if self.panics {
            panic!("failing stream");
        }
        Err(LuceneError::illegal_state("failing stream".to_string()))
    }

    fn close(&mut self) -> Result<()> {
        self.closed.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn attribute_source(&self) -> &AttributeSource {
        &self.attributes
    }

    fn attribute_source_mut(&mut self) -> &mut AttributeSource {
        &mut self.attributes
    }
}

/// An analyzer whose stream, normalization included, is a [`FailingStream`].
pub struct FailingAnalyzer {
    state: AnalyzerState,
    panics: bool,
    closed: Arc<AtomicUsize>,
}

impl FailingAnalyzer {
    pub fn new(panics: bool, closed: &Arc<AtomicUsize>) -> Self {
        Self {
            state: AnalyzerState::new(Box::new(GlobalReuseStrategy)),
            panics,
            closed: Arc::clone(closed),
        }
    }
}

impl std::fmt::Debug for FailingAnalyzer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FailingAnalyzer")
    }
}

impl Analyzer for FailingAnalyzer {
    fn analyzer_state(&self) -> &AnalyzerState {
        &self.state
    }

    fn java_class_name(&self) -> &'static str {
        "FailingAnalyzer"
    }

    fn create_components(&self, _field_name: Option<&str>) -> Result<TokenStreamComponents> {
        Ok(TokenStreamComponents::new(
            Box::new(|_reader| Ok(())),
            Arc::new(AtomicRefCell::new(FailingStream::new(
                self.panics,
                &self.closed,
            ))),
        ))
    }

    fn normalize_token_stream(
        &self,
        _field_name: Option<&str>,
        _input: Box<dyn TokenStream>,
    ) -> Box<dyn TokenStream> {
        Box::new(FailingStream::new(self.panics, &self.closed))
    }
}

/// Runs `consume` with an error and with a panic, handing it the flag and the
/// count of closes, and checks that the failure leaves it and that the stream
/// is closed as often as Lucene closes it.
pub fn check(what: &str, closes: usize, consume: impl Fn(bool, &Arc<AtomicUsize>) -> Result<()>) {
    for panics in [false, true] {
        let case = format!("{what}, panics: {panics}");
        let closed = Arc::new(AtomicUsize::new(0));
        let failure = match catch_unwind(AssertUnwindSafe(|| consume(panics, &closed))) {
            Ok(Ok(())) => panic!("{case}: no failure"),
            Ok(Err(error)) => {
                assert!(!panics, "{case}: {error}");
                error.to_string()
            }
            Err(payload) => {
                assert!(panics, "{case}: panicked");
                assert_eq!(
                    payload.downcast_ref::<&str>(),
                    Some(&"failing stream"),
                    "{case}"
                );
                "a panic".to_string()
            }
        };
        assert_eq!(
            closed.load(Ordering::SeqCst),
            closes,
            "{case}: closes after {failure}"
        );
    }
}

/// [`check`] for a consumer of an analyzer that closes the stream once.
pub fn check_analyzer(what: &str, consume: impl Fn(Arc<dyn Analyzer>) -> Result<()>) {
    check_analyzer_closes(what, 1, consume);
}

/// [`check`] for a consumer of an analyzer.
pub fn check_analyzer_closes(
    what: &str,
    closes: usize,
    consume: impl Fn(Arc<dyn Analyzer>) -> Result<()>,
) {
    check(what, closes, |panics, closed| {
        consume(Arc::new(FailingAnalyzer::new(panics, closed)))
    });
}

/// [`check`] for a consumer of a token stream that closes it once.
pub fn check_stream(what: &str, consume: impl Fn(FailingStream) -> Result<()>) {
    check(what, 1, |panics, closed| {
        consume(FailingStream::new(panics, closed))
    });
}
