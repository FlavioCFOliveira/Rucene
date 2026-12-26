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

//! The mutable entry the dictionary is enumerated with, ported from
//! `org.apache.lucene.analysis.hunspell.FlyweightEntry`.

/// Java's `CharSequence`, as the package reads one: a length and the unit at
/// an index.
pub trait CharSequence {
    /// Equivalent to `length()`.
    fn length(&self) -> usize;

    /// Equivalent to `charAt(int)`.
    fn char_at(&self, index: usize) -> u16;

    /// Appends the units to `sb`: `StringBuilder.append(CharSequence)`, one
    /// virtual call for the whole sequence instead of one per unit.
    fn append_to(&self, sb: &mut Vec<u16>) {
        sb.extend((0..self.length()).map(|i| self.char_at(i)));
    }
}

impl CharSequence for [u16] {
    fn length(&self) -> usize {
        self.len()
    }

    fn char_at(&self, index: usize) -> u16 {
        self[index]
    }
}

/// A `CharsRef` over units held elsewhere.
impl CharSequence for &[u16] {
    fn length(&self) -> usize {
        self.len()
    }

    fn char_at(&self, index: usize) -> u16 {
        self[index]
    }

    fn append_to(&self, sb: &mut Vec<u16>) {
        sb.extend_from_slice(self);
    }
}

impl CharSequence for Vec<u16> {
    fn length(&self) -> usize {
        self.len()
    }

    fn char_at(&self, index: usize) -> u16 {
        self[index]
    }
}

/// A mutable entry object used when enumerating dictionary entries.
///
/// Equivalent to `org.apache.lucene.analysis.hunspell.FlyweightEntry`. The
/// root and the forms are returned as the active parts of Java's `CharsRef`
/// and `IntsRef`, which the enumeration reuses.
pub trait FlyweightEntry {
    /// Whether this entry's root is title-cased.
    ///
    /// Equivalent to `hasTitleCase()`.
    fn has_title_case(&self) -> bool;

    /// The dictionary root.
    ///
    /// Equivalent to `root()`.
    fn root(&self) -> &[u16];

    /// The lower-case dictionary root.
    ///
    /// Equivalent to `lowerCaseRoot()`, which returns a `CharSequence`: the
    /// units of the lower-case root, or a view that folds each unit of the
    /// root as it is read.
    fn lower_case_root(&self) -> &dyn CharSequence;

    /// Encoded form data for this entry.
    ///
    /// Equivalent to `forms()`.
    fn forms(&mut self) -> &[i32];
}
