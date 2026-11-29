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

//! Folds all Unicode digits to Basic Latin digits, ported from
//! `org.apache.lucene.analysis.core.DecimalDigitFilter`.

use rucene::analysis::{CharTermAttribute, TokenFilter, TokenFilterLogic, TokenStream};
use rucene::error::Result;
use rucene::util::attribute::AttributeSource;

use crate::analysis::util::stemmer_util::StemmerUtil;
use crate::jdk::character::{code_point_at, get_numeric_value, is_digit};

/// The body of [`DecimalDigitFilter`]: what Lucene's `DecimalDigitFilter`
/// adds to `TokenFilter`.
#[derive(Clone, Copy, Debug, Default)]
pub struct DecimalDigitFilterLogic;

impl TokenFilterLogic for DecimalDigitFilterLogic {
    /// Equivalent to `DecimalDigitFilter.incrementToken()`
    /// (`DecimalDigitFilter.java:38-60`).
    fn increment_token(
        &mut self,
        source: &mut AttributeSource,
        input: &mut dyn TokenStream,
    ) -> Result<bool> {
        if input.increment_token()? {
            let mut term_att = source
                .get_attribute_interface_mut::<dyn CharTermAttribute>()
                .expect("INVARIANT: the constructor added the CharTermAttribute");
            let mut length = term_att.length();

            let mut i = 0;
            while i < length {
                let buffer = term_att.buffer_mut();
                let ch = code_point_at(buffer, i, length);
                // look for digits outside of basic latin
                if ch > 0x7F && is_digit(ch) {
                    // replace with equivalent basic latin digit
                    buffer[i] = (i32::from(b'0') + get_numeric_value(ch)) as u16;
                    // if the original was supplementary, shrink the string
                    if ch > 0xFFFF {
                        length = StemmerUtil::delete(buffer, i + 1, length);
                        term_att.set_length(length);
                    }
                }
                i += 1;
            }

            Ok(true)
        } else {
            Ok(false)
        }
    }
}

/// Folds all Unicode digits in `[:General_Category=Decimal_Number:]` to Basic
/// Latin digits (`0-9`).
///
/// Equivalent to `org.apache.lucene.analysis.core.DecimalDigitFilter`.
pub type DecimalDigitFilter = TokenFilter<DecimalDigitFilterLogic>;

/// Creates a new DecimalDigitFilter over `input`.
///
/// Equivalent to `DecimalDigitFilter(TokenStream)`, which adds the
/// `CharTermAttribute`.
///
/// # Errors
///
/// What the stream's attribute factory raises for an interface it cannot
/// implement, as Java's `addAttribute` throws.
pub fn new_decimal_digit_filter(input: Box<dyn TokenStream>) -> Result<DecimalDigitFilter> {
    let mut filter = TokenFilter::new(input, DecimalDigitFilterLogic);
    filter
        .attribute_source_mut()
        .add_attribute_interface::<dyn CharTermAttribute>()?;
    Ok(filter)
}
