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

//! A filter that stems words using a Snowball-generated stemmer, ported from
//! `org.apache.lucene.analysis.snowball.SnowballFilter`.

use std::sync::Arc;

use rucene::analysis::{
    AttributeHandle, CharTermAttribute, KeywordAttribute, TokenFilter, TokenFilterLogic,
    TokenStream,
};
use rucene::error::{LuceneError, Result};
use rucene::util::attribute::AttributeSource;

use crate::spi::snowball_stemmer_classes;
use crate::tartarus::snowball::snowball_program::SnowballProgram;
use crate::tartarus::snowball::snowball_stemmer::SnowballStemmer;

/// The body of [`SnowballFilter`]: what Lucene's `SnowballFilter` adds to
/// `TokenFilter`, its `stemmer`.
#[derive(Debug)]
pub struct SnowballFilterLogic {
    stemmer: Box<dyn SnowballStemmer>,
    /// `private final CharTermAttribute termAtt = addAttribute(CharTermAttribute.class)`.
    term_att: AttributeHandle<dyn CharTermAttribute>,
    /// `private final KeywordAttribute keywordAttr = addAttribute(KeywordAttribute.class)`.
    keyword_attr: AttributeHandle<dyn KeywordAttribute>,
    /// The buffer handed to the stemmer and taken back after each token,
    /// reused across tokens.
    units: Vec<u16>,
}

impl TokenFilterLogic for SnowballFilterLogic {
    /// Returns the next input Token, after being stemmed.
    ///
    /// Equivalent to `SnowballFilter.incrementToken()`.
    ///
    /// **Divergence from Lucene 10.5.0.** Java hands the term buffer itself
    /// to the stemmer (`setCurrent(termBuffer, length)`), which edits it in
    /// place, and copies the stemmer's buffer back only when the stemmer
    /// replaced it with a longer one; otherwise it just sets the new length.
    /// The stemmer owns its buffer here (no shared array in Rust), so the
    /// term's units are copied into it and the result is always copied back:
    /// the term is the same.
    fn increment_token(
        &mut self,
        _source: &mut AttributeSource,
        input: &mut dyn TokenStream,
    ) -> Result<bool> {
        if input.increment_token()? {
            // PERF: through the fields' handles, as Java's fields, with no
            // attribute lookup by type per token (rmp #679).
            let is_keyword = self.keyword_attr.borrow().is_keyword();
            if !is_keyword {
                let mut term_att = self.term_att.borrow_mut();
                stem_term(&mut *self.stemmer, &mut self.units, &mut *term_att);
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

/// The stemming step of `SnowballFilter.incrementToken()` on a term that is
/// not a keyword (`SnowballFilter.java:92-108`): the stemmer's buffer set to
/// the term, `stem()`, and the stem copied back. Shared by the filter and its
/// owned stage.
fn stem_term<A: CharTermAttribute + ?Sized>(
    stemmer: &mut dyn SnowballStemmer,
    units: &mut Vec<u16>,
    term_att: &mut A,
) {
    // `stemmer.setCurrent(termAtt.buffer(), termAtt.length())`: Java hands
    // the term's array to the stemmer; the stemmer owns its buffer here, so
    // the term's units are copied into it.
    let mut term_buffer = std::mem::take(units);
    term_buffer.clear();
    term_buffer.extend_from_slice(&term_att.buffer()[..term_att.length()]);
    let length = term_buffer.len() as i32;
    AsMut::<SnowballProgram>::as_mut(stemmer).set_current_buffer(term_buffer, length);
    stemmer.stem();
    let program = AsRef::<SnowballProgram>::as_ref(stemmer);
    let final_term = program.get_current_buffer();
    let new_length = program.get_current_buffer_length() as usize;
    term_att.copy_buffer(final_term, 0, new_length);
    // The stemmer's buffer (the one handed over, or its longer replacement)
    // is kept for the next token.
    *units = AsMut::<SnowballProgram>::as_mut(stemmer).take_current_buffer();
}

/// `SnowballFilter` as an owned stage (see [`rucene::analysis::owned`]):
/// the same keyword test and stemming step as [`SnowballFilterLogic`].
#[doc(hidden)]
#[derive(Debug)]
pub struct OwnedSnowballFilter {
    stemmer: Box<dyn SnowballStemmer>,
    units: Vec<u16>,
}

impl OwnedSnowballFilter {
    /// The stage of `new SnowballFilter(input, stemmer)`.
    pub fn new(stemmer: Box<dyn SnowballStemmer>) -> Self {
        Self {
            stemmer,
            units: Vec::new(),
        }
    }
}

impl rucene::analysis::owned::OwnedTokenFilter for OwnedSnowballFilter {
    #[inline]
    fn increment_token(
        &mut self,
        attrs: &mut rucene::analysis::owned::TokenAttrs<'_>,
        input: &mut dyn rucene::analysis::owned::OwnedInput,
    ) -> Result<bool> {
        if !input.increment_token(attrs)? {
            return Ok(false);
        }
        if !attrs.is_keyword() {
            stem_term(&mut *self.stemmer, &mut self.units, &mut *attrs.term);
        }
        Ok(true)
    }
}

/// A filter that stems words using a Snowball-generated stemmer.
///
/// Available stemmers are listed in `org.tartarus.snowball.ext`.
///
/// **NOTE**: `SnowballFilter` expects lowercased text.
///
/// * For the Turkish language, see `TurkishLowerCaseFilter`.
/// * For other languages, see `LowerCaseFilter`.
///
/// Note: This filter is aware of the `KeywordAttribute`. To prevent certain
/// terms from being passed to the stemmer `KeywordAttribute.isKeyword()`
/// should be set to `true` in a previous `TokenStream`.
///
/// Note: For including the original term as well as the stemmed version,
/// see `org.apache.lucene.analysis.miscellaneous.KeywordRepeatFilterFactory`.
///
/// Equivalent to `org.apache.lucene.analysis.snowball.SnowballFilter`.
pub type SnowballFilter = TokenFilter<SnowballFilterLogic>;

/// Equivalent to `SnowballFilter(TokenStream input, SnowballStemmer
/// stemmer)`, whose fields add the `CharTermAttribute` and the
/// `KeywordAttribute`, in that order. Java's `Objects.requireNonNull(stemmer,
/// "stemmer")` has no counterpart: a `Box` is never null.
///
/// # Errors
///
/// What the stream's attribute factory raises for an interface it cannot
/// implement, as Java's `addAttribute` throws.
pub fn new_snowball_filter(
    input: Box<dyn TokenStream>,
    stemmer: Box<dyn SnowballStemmer>,
) -> Result<SnowballFilter> {
    TokenFilter::with_logic(input, |source| {
        let term_att = AttributeHandle::add(source)?;
        let keyword_attr = AttributeHandle::add(source)?;
        Ok(SnowballFilterLogic {
            stemmer,
            term_att,
            keyword_attr,
            units: Vec::new(),
        })
    })
}

/// Construct the named stemming filter.
///
/// Available stemmers are listed in `org.tartarus.snowball.ext`. The name of
/// a stemmer is the part of the class name before "Stemmer", e.g., the
/// stemmer in `org.tartarus.snowball.ext.EnglishStemmer` is named
/// "English". `in` is the input tokens to stem, `name` the name of a
/// stemmer.
///
/// Equivalent to `SnowballFilter(TokenStream in, String name)`. The name
/// "German2" stands for "German", as in Java. The stemmer is resolved
/// before the filter adds its attributes, where Java adds them first: the
/// input is consumed either way, so the order is not observable.
///
/// **Divergence from Lucene 10.5.0.** Java loads the class
/// `"org.tartarus.snowball.ext." + name + "Stemmer"` with `Class.forName`
/// and calls its public no-argument constructor; Rust has no runtime class
/// loading, so the class is looked up in [`snowball_stemmer_classes`], which
/// holds the 30 stemmers of `org.tartarus.snowball.ext` and what an
/// application registers. A name the table lacks fails as Java's
/// `ReflectiveOperationException` (`ClassNotFoundException`) path does.
///
/// # Errors
///
/// `IllegalArgumentException("Invalid stemmer class specified: " + name)`
/// when no stemmer class has that name (Java's cause, the reflective
/// exception, is rendered as `ClassNotFoundException` with the class name);
/// and what [`new_snowball_filter`] raises.
pub fn new_snowball_filter_by_name(
    input: Box<dyn TokenStream>,
    name: &str,
) -> Result<SnowballFilter> {
    // it was called "German2" for eons, but snowball folded it into "German" and deleted "German2"
    // for now, don't annoy our users...
    let name = if name == "German2" { "German" } else { name };
    let class_name = format!("org.tartarus.snowball.ext.{name}Stemmer");
    let stem_class = snowball_stemmer_classes()
        .read()
        .expect("INVARIANT: no thread panics while holding the stemmer class table")
        .find_class(&class_name)
        .cloned();
    match stem_class {
        Ok(stem_class) => new_snowball_filter(input, stem_class()()),
        Err(_) => Err(LuceneError::illegal_argument_with_cause(
            format!("Invalid stemmer class specified: {name}"),
            Arc::new(LuceneError::unchecked(
                "java.lang.ClassNotFoundException",
                class_name,
            )),
        )),
    }
}
