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

//! Factory for `ClassicFilter`, ported from
//! `org.apache.lucene.analysis.classic.ClassicFilterFactory`.

use std::sync::Arc;

use rucene::analysis::factories::{
    AbstractAnalysisFactory, AnalysisFactoryClass, SPINameField, TokenFilterFactory,
};
use rucene::analysis::TokenStream;
use rucene::error::Result;
use rucene::util::java_collections::JavaHashMap;

use super::classic_filter::new_classic_filter;
use crate::spi::check_unknown_parameters;

/// Factory for `ClassicFilter`.
///
/// ```text
/// <fieldType name="text_clssc" class="solr.TextField" positionIncrementGap="100">
///   <analyzer>
///     <tokenizer class="solr.ClassicTokenizerFactory"/>
///     <filter class="solr.ClassicFilterFactory"/>
///   </analyzer>
/// </fieldType>
/// ```
///
/// Equivalent to `org.apache.lucene.analysis.classic.ClassicFilterFactory`
/// (since 3.1.0).
#[derive(Debug)]
pub struct ClassicFilterFactory {
    base: AbstractAnalysisFactory,
}

impl ClassicFilterFactory {
    /// SPI name
    ///
    /// Equivalent to `ClassicFilterFactory.NAME`.
    pub const NAME: &'static str = "classic";

    /// Creates a new ClassicFilterFactory
    ///
    /// Equivalent to `ClassicFilterFactory(Map<String, String>)`.
    ///
    /// # Errors
    ///
    /// Returns what [`AbstractAnalysisFactory::new`] returns, and
    /// `IllegalArgumentException` for a leftover argument.
    pub fn new(args: &mut JavaHashMap<String>) -> Result<Self> {
        let base = AbstractAnalysisFactory::new(args)?;
        check_unknown_parameters(args)?;
        Ok(Self { base })
    }

    /// Default ctor for compatibility with SPI
    ///
    /// Equivalent to `ClassicFilterFactory()`.
    ///
    /// # Errors
    ///
    /// Always: [`AbstractAnalysisFactory::default_ctor_exception`].
    pub fn new_without_args() -> Result<Self> {
        Err(AbstractAnalysisFactory::default_ctor_exception())
    }

    /// The members this factory inherits from `AbstractAnalysisFactory`.
    pub fn base(&self) -> &AbstractAnalysisFactory {
        &self.base
    }

    /// The factory's class, as `META-INF/services/org.apache.lucene.analysis.TokenFilterFactory`
    /// names it: `ClassicFilterFactory.class`, with its `NAME` field and its
    /// `Map<String, String>` constructor.
    pub const fn class() -> AnalysisFactoryClass<dyn TokenFilterFactory> {
        AnalysisFactoryClass::new(
            "org.apache.lucene.analysis.classic.ClassicFilterFactory",
            SPINameField::Declared(Self::NAME),
            Some(Self::new_from_map),
        )
    }

    /// The `Map<String, String>` constructor, as [`class`](Self::class)
    /// exposes it.
    fn new_from_map(args: &mut JavaHashMap<String>) -> Result<Arc<dyn TokenFilterFactory>> {
        Ok(Arc::new(Self::new(args)?))
    }
}

impl TokenFilterFactory for ClassicFilterFactory {
    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.analysis.classic.ClassicFilterFactory"
    }

    /// Equivalent to `ClassicFilterFactory.create(TokenStream)`, `new
    /// ClassicFilter(input)`.
    fn create(&self, input: Box<dyn TokenStream>) -> Result<Box<dyn TokenStream>> {
        Ok(Box::new(new_classic_filter(input)?))
    }
}
