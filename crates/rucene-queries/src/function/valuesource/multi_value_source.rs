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

//! Port of `MultiValueSource.java`, of the Java package
//! `org.apache.lucene.queries.function.valuesource`.

use crate::function::value_source::ValueSource;

/// A [`ValueSource`] that abstractly represents value sources which return
/// multiple values.
///
/// Equivalent to the abstract class
/// `org.apache.lucene.queries.function.valuesource.MultiValueSource`.
///
/// Deprecated: unused and will be removed.
///
/// ```compile_fail
/// #![deny(deprecated)]
/// use rucene_queries::function::valuesource::multi_value_source::MultiValueSource;
/// ```
#[deprecated(note = "unused and will be removed")]
pub trait MultiValueSource: ValueSource {
    /// The number of values each document has.
    ///
    /// Equivalent to the abstract `MultiValueSource.dimension()`.
    fn dimension(&self) -> i32;
}
