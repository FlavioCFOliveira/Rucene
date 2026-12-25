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

//! Factory for `ThaiTokenizer`, ported from
//! `org.apache.lucene.analysis.th.ThaiTokenizerFactory`.

use std::sync::Arc;

use rucene::analysis::factories::{
    AbstractAnalysisFactory, AnalysisFactoryClass, FactoryTokenizer, SPINameField, TokenizerFactory,
};
use rucene::analysis::{CharArraySet, Tokenizer, TokenizerLogic};
use rucene::error::Result;
use rucene::util::attribute::AttributeFactory;
use rucene::util::java_collections::JavaHashMap;
use rucene::util::resource_loader::{ResourceLoader, ResourceLoaderAware};

use super::thai_tokenizer::{thai_tokenizer_parts, DEFAULT_BUFFER_SIZE};
use crate::spi::check_unknown_parameters;

/// Factory for [`ThaiTokenizer`](super::thai_tokenizer::ThaiTokenizer).
///
/// ```xml
/// <fieldType name="text_thai" class="solr.TextField" positionIncrementGap="100">
///   <analyzer>
///     <tokenizer class="solr.ThaiTokenizerFactory" dictionary="custom_words.txt"/>
///   </analyzer>
/// </fieldType>
/// ```
///
/// Both attributes are optional: `dictionary` names a file of words that stay
/// whole, one per line, and `bufferSize` (default 1024) is the size of the
/// tokenizer's buffer in UTF-16 units; a size below 1 is refused when a
/// tokenizer is created.
///
/// Equivalent to `org.apache.lucene.analysis.th.ThaiTokenizerFactory`
/// (since 4.10.0, SPI name `thai`).
#[derive(Debug)]
pub struct ThaiTokenizerFactory {
    base: AbstractAnalysisFactory,
    dict_file: Option<String>,
    buffer_size: i32,
    dictionary: Option<Arc<CharArraySet>>,
}

impl ThaiTokenizerFactory {
    /// SPI name: `ThaiTokenizerFactory.NAME`.
    pub const NAME: &'static str = "thai";

    /// Creates a new ThaiTokenizerFactory
    ///
    /// Equivalent to `ThaiTokenizerFactory(Map<String, String>)`.
    ///
    /// # Errors
    ///
    /// What `AbstractAnalysisFactory` raises, `NumberFormatException` for a
    /// `bufferSize` that is not an integer, and
    /// `IllegalArgumentException("Unknown parameters: ...")` for arguments
    /// left over.
    pub fn new(args: &mut JavaHashMap<String>) -> Result<Self> {
        let base = AbstractAnalysisFactory::new(args)?;
        let dict_file = AbstractAnalysisFactory::get(args, "dictionary");
        let buffer_size =
            AbstractAnalysisFactory::get_int(args, "bufferSize", DEFAULT_BUFFER_SIZE)?;
        check_unknown_parameters(args)?;
        Ok(Self {
            base,
            dict_file,
            buffer_size,
            dictionary: None,
        })
    }

    /// Default ctor for compatibility with SPI
    ///
    /// Equivalent to `ThaiTokenizerFactory()`.
    ///
    /// # Errors
    ///
    /// Always: `defaultCtorException()`.
    pub fn new_without_args() -> Result<Self> {
        Err(AbstractAnalysisFactory::default_ctor_exception())
    }

    /// The inherited `AbstractAnalysisFactory` state.
    pub fn base(&self) -> &AbstractAnalysisFactory {
        &self.base
    }

    /// The class of this factory, as the SPI loader registers it.
    pub const fn class() -> AnalysisFactoryClass<dyn TokenizerFactory> {
        AnalysisFactoryClass::new(
            "org.apache.lucene.analysis.th.ThaiTokenizerFactory",
            SPINameField::Declared(Self::NAME),
            Some(Self::new_from_map),
        )
    }

    fn new_from_map(args: &mut JavaHashMap<String>) -> Result<Arc<dyn TokenizerFactory>> {
        Ok(Arc::new(Self::new(args)?))
    }
}

impl ResourceLoaderAware for ThaiTokenizerFactory {
    /// Equivalent to `ThaiTokenizerFactory.inform(ResourceLoader)`.
    fn inform(&mut self, loader: &dyn ResourceLoader) -> Result<()> {
        if let Some(dict_file) = self.dict_file.as_deref() {
            self.dictionary =
                AbstractAnalysisFactory::get_word_set(loader, Some(dict_file), false)?
                    .map(Arc::new);
        }
        Ok(())
    }
}

impl TokenizerFactory for ThaiTokenizerFactory {
    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.analysis.th.ThaiTokenizerFactory"
    }

    /// Equivalent to `ThaiTokenizerFactory.create(AttributeFactory)`, `new
    /// ThaiTokenizer(factory, dictionary, bufferSize)`.
    fn create_with_factory(&self, factory: Arc<dyn AttributeFactory>) -> Result<FactoryTokenizer> {
        let (source, adapter) =
            thai_tokenizer_parts(factory, self.dictionary.clone(), self.buffer_size)?;
        let logic: Box<dyn TokenizerLogic> = Box::new(adapter);
        Ok(Tokenizer::with_source(source, logic))
    }

    fn as_resource_loader_aware(&mut self) -> Option<&mut dyn ResourceLoaderAware> {
        Some(self)
    }
}
