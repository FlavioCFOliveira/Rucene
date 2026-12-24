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

//! A `TokenFilter` that applies `ThaiNormalizer` to normalize Thai
//! characters, ported from
//! `org.apache.lucene.analysis.th.ThaiNormalizationFilter` (since Lucene
//! 10.6.0).

use rucene::analysis::{
    AttributeHandle, CharTermAttribute, KeywordAttribute, TokenFilter, TokenFilterLogic,
    TokenStream,
};
use rucene::error::Result;
use rucene::util::attribute::AttributeSource;

use super::thai_normalizer::ThaiNormalizer;

/// The body of [`ThaiNormalizationFilter`]: what Lucene's
/// `ThaiNormalizationFilter` adds to `TokenFilter`.
#[derive(Debug)]
pub struct ThaiNormalizationFilterLogic {
    normalizer: ThaiNormalizer,
    term_att: AttributeHandle<dyn CharTermAttribute>,
    keyword_att: AttributeHandle<dyn KeywordAttribute>,
}

impl TokenFilterLogic for ThaiNormalizationFilterLogic {
    /// Equivalent to `ThaiNormalizationFilter.incrementToken()`.
    fn increment_token(
        &mut self,
        _source: &mut AttributeSource,
        input: &mut dyn TokenStream,
    ) -> Result<bool> {
        if input.increment_token()? {
            if !self.keyword_att.borrow().is_keyword() {
                let mut term_att = self.term_att.borrow_mut();
                let length = term_att.length();
                let newlen = self.normalizer.normalize(term_att.buffer_mut(), length);
                term_att.set_length(newlen);
            }
            return Ok(true);
        }
        Ok(false)
    }
}

/// A `TokenFilter` that applies [`ThaiNormalizer`] to normalize Thai
/// characters. A token whose `KeywordAttribute` is set is left as it is.
///
/// Equivalent to `org.apache.lucene.analysis.th.ThaiNormalizationFilter`.
pub type ThaiNormalizationFilter = TokenFilter<ThaiNormalizationFilterLogic>;

/// Equivalent to `ThaiNormalizationFilter(TokenStream)`, whose attribute
/// fields add the `CharTermAttribute` and the `KeywordAttribute`.
///
/// # Errors
///
/// What the stream's attribute factory raises for an interface it cannot
/// implement, as Java's `addAttribute` throws.
pub fn new_thai_normalization_filter(
    input: Box<dyn TokenStream>,
) -> Result<ThaiNormalizationFilter> {
    TokenFilter::with_logic(input, |source: &mut AttributeSource| {
        Ok(ThaiNormalizationFilterLogic {
            normalizer: ThaiNormalizer::new(),
            term_att: AttributeHandle::add(source)?,
            keyword_att: AttributeHandle::add(source)?,
        })
    })
}
