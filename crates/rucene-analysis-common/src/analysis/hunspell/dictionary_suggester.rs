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

//! The replaceable last phase of the suggestions, ported from
//! `org.apache.lucene.analysis.hunspell.DictionarySuggester` (since Lucene
//! 10.6.0).

use rucene::error::Result;

use super::hunspell::Hunspell;
use super::suggestible_entry_cache::SuggestibleEntryCache;
use super::suggestion::Suggestion;
use super::word_case::WordCase;

/// Generates suggestions by traversing dictionary entries.
///
/// Equivalent to `org.apache.lucene.analysis.hunspell.DictionarySuggester`. It
/// is a functional interface in Java, so every closure of the method's
/// signature implements it. The words are UTF-16 units, as Java's `String`s
/// are, so that a lone surrogate passes through unchanged;
/// [`Hunspell::spell_units`] checks such a word.
pub trait DictionarySuggester: Send + Sync {
    /// Returns the raw suggestions to add.
    ///
    /// * `hunspell`: spell checker configured for suggestion generation
    /// * `suggestible_entry_cache`: optional cache from
    ///   [`Suggester::with_suggestible_entry_cache`](super::suggester::Suggester::with_suggestible_entry_cache),
    ///   or `None`
    /// * `lower_case`: the lower-case misspelled word
    /// * `word_case`: case of the misspelled word before lower-casing
    /// * `suggestions`: suggestions already found by earlier phases, without
    ///   duplicates, in the order they were found (Java's `LinkedHashSet`)
    ///
    /// Equivalent to `suggest(Hunspell, SuggestibleEntryCache, String,
    /// WordCase, Set<Suggestion>)`.
    ///
    /// # Errors
    ///
    /// What the implementation raises, which ends the suggestion.
    fn suggest(
        &self,
        hunspell: &Hunspell,
        suggestible_entry_cache: Option<&SuggestibleEntryCache>,
        lower_case: &[u16],
        word_case: WordCase,
        suggestions: &[Suggestion],
    ) -> Result<Vec<Vec<u16>>>;
}

impl<F> DictionarySuggester for F
where
    F: Fn(
            &Hunspell,
            Option<&SuggestibleEntryCache>,
            &[u16],
            WordCase,
            &[Suggestion],
        ) -> Result<Vec<Vec<u16>>>
        + Send
        + Sync,
{
    fn suggest(
        &self,
        hunspell: &Hunspell,
        suggestible_entry_cache: Option<&SuggestibleEntryCache>,
        lower_case: &[u16],
        word_case: WordCase,
        suggestions: &[Suggestion],
    ) -> Result<Vec<Vec<u16>>> {
        self(
            hunspell,
            suggestible_entry_cache,
            lower_case,
            word_case,
            suggestions,
        )
    }
}
