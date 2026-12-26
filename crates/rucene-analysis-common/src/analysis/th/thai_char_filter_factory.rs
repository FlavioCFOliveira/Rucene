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

//! Factory for `ThaiCharFilter`, ported from
//! `org.apache.lucene.analysis.th.ThaiCharFilterFactory`.

use std::sync::Arc;

use rucene::analysis::factories::{
    AbstractAnalysisFactory, AnalysisFactoryClass, CharFilterFactory, SPINameField,
};
use rucene::analysis::CharReader;
use rucene::error::Result;
use rucene::util::java_collections::JavaHashMap;

use super::thai_char_filter::ThaiCharFilter;
use crate::spi::check_unknown_parameters;

/// Factory for `ThaiCharFilter`.
///
/// ```text
/// <fieldType name="text_th" class="solr.TextField" positionIncrementGap="100">
///   <analyzer>
///     <charFilter name="thai"/>
///     <tokenizer name="thai"/>
///   </analyzer>
/// </fieldType>
/// ```
///
/// Equivalent to `org.apache.lucene.analysis.th.ThaiCharFilterFactory` (since 10.6.0).
#[derive(Debug)]
pub struct ThaiCharFilterFactory {
    base: AbstractAnalysisFactory,
}

impl ThaiCharFilterFactory {
    /// SPI name.
    ///
    /// Equivalent to `ThaiCharFilterFactory.NAME`.
    pub const NAME: &'static str = "thai";

    /// Creates a new ThaiCharFilterFactory
    ///
    /// Equivalent to `ThaiCharFilterFactory(Map<String, String>)`.
    ///
    /// # Errors
    ///
    /// Returns what [`AbstractAnalysisFactory::new`] returns, and `IllegalArgumentException` for a leftover argument.
    pub fn new(args: &mut JavaHashMap<String>) -> Result<Self> {
        let base = AbstractAnalysisFactory::new(args)?;
        check_unknown_parameters(args)?;
        Ok(Self { base })
    }

    /// Default constructor.
    ///
    /// Equivalent to `ThaiCharFilterFactory()`, `this(Map.of())`: unlike the
    /// other factories' it does not throw.
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new), which an empty map gives no reason to fail.
    pub fn new_without_args() -> Result<Self> {
        Self::new(&mut JavaHashMap::new())
    }

    /// The members this factory inherits from `AbstractAnalysisFactory`.
    pub fn base(&self) -> &AbstractAnalysisFactory {
        &self.base
    }

    /// The factory's class, as `META-INF/services/org.apache.lucene.analysis.CharFilterFactory`
    /// names it: `ThaiCharFilterFactory.class`, with its `NAME` field and its
    /// `Map<String, String>` constructor.
    pub const fn class() -> AnalysisFactoryClass<dyn CharFilterFactory> {
        AnalysisFactoryClass::new(
            "org.apache.lucene.analysis.th.ThaiCharFilterFactory",
            SPINameField::Declared(Self::NAME),
            Some(Self::new_from_map),
        )
    }

    /// The `Map<String, String>` constructor, as [`class`](Self::class)
    /// exposes it.
    fn new_from_map(args: &mut JavaHashMap<String>) -> Result<Arc<dyn CharFilterFactory>> {
        Ok(Arc::new(Self::new(args)?))
    }
}

impl CharFilterFactory for ThaiCharFilterFactory {
    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.analysis.th.ThaiCharFilterFactory"
    }

    /// Equivalent to `ThaiCharFilterFactory.create(Reader)`, `new ThaiCharFilter(input)`.
    fn create(&self, input: Box<dyn CharReader>) -> Result<Box<dyn CharReader>> {
        Ok(Box::new(ThaiCharFilter::new(input)))
    }

    /// Equivalent to `ThaiCharFilterFactory.normalize(Reader)`, `create(input)`.
    fn normalize(&self, input: Box<dyn CharReader>) -> Result<Box<dyn CharReader>> {
        self.create(input)
    }
}
