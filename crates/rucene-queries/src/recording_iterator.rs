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

//! A recording iterator for the tests of the crate's forwarding handles
//! (rmp #771): every bulk method notes its call and answers a value no
//! default implementation gives, so a handle that falls back to the trait's
//! default is seen in both.

use std::cell::RefCell;
use std::rc::Rc;

use rucene::error::Result;
use rucene::search::doc_id_set_iterator::DocIdSetIterator;
use rucene::search::two_phase_iterator::TwoPhaseIterator;
use rucene::util::FixedBitSet;

/// The calls received, in order.
pub(crate) type Calls = Rc<RefCell<Vec<String>>>;

/// Notes every bulk call as `<name>.<method>(<arguments>)`.
pub(crate) struct RecordingIterator {
    pub(crate) name: &'static str,
    pub(crate) calls: Calls,
    pub(crate) doc: i32,
}

impl RecordingIterator {
    pub(crate) fn new(name: &'static str, calls: &Calls) -> Self {
        Self {
            name,
            calls: Rc::clone(calls),
            doc: -1,
        }
    }

    fn note(&self, call: String) {
        self.calls
            .borrow_mut()
            .push(format!("{}.{call}", self.name));
    }
}

impl DocIdSetIterator for RecordingIterator {
    fn doc_id(&self) -> i32 {
        self.doc
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.doc += 1;
        Ok(self.doc)
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.doc = target;
        Ok(target)
    }

    fn cost(&self) -> i64 {
        99
    }

    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        self.note(format!("into_bit_set({up_to}, {offset})"));
        bit_set.set(3);
        Ok(())
    }

    fn into_array(&mut self, up_to: i32, docs: &mut [i32]) -> Result<usize> {
        self.note(format!("into_array({up_to}, {})", docs.len()));
        docs[0] = 41;
        Ok(1)
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        self.note("doc_id_run_end()".to_string());
        Ok(77)
    }
}

/// The two-phase counterpart of [`RecordingIterator`].
pub(crate) struct RecordingTwoPhase {
    pub(crate) approximation: RecordingIterator,
    calls: Calls,
}

impl RecordingTwoPhase {
    pub(crate) fn new(calls: &Calls) -> Self {
        Self {
            approximation: RecordingIterator::new("approximation", calls),
            calls: Rc::clone(calls),
        }
    }

    fn note(&self, call: String) {
        self.calls.borrow_mut().push(format!("two_phase.{call}"));
    }
}

impl TwoPhaseIterator for RecordingTwoPhase {
    fn approximation(&mut self) -> &mut dyn DocIdSetIterator {
        &mut self.approximation
    }

    fn approximation_ref(&self) -> &dyn DocIdSetIterator {
        &self.approximation
    }

    fn matches(&mut self) -> Result<bool> {
        self.note("matches()".to_string());
        Ok(true)
    }

    fn match_cost(&self) -> f32 {
        8.5
    }

    fn doc_id_run_end(&mut self) -> Result<i32> {
        self.note("doc_id_run_end()".to_string());
        Ok(55)
    }

    fn into_bit_set(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        self.note(format!("into_bit_set({up_to}, {offset})"));
        bit_set.set(5);
        Ok(())
    }

    fn apply_mask(&mut self, up_to: i32, bit_set: &mut FixedBitSet, offset: i32) -> Result<()> {
        self.note(format!("apply_mask({up_to}, {offset})"));
        bit_set.set(6);
        Ok(())
    }
}

/// Asserts that every bulk method of `handle` reaches the
/// [`RecordingIterator`] called `name`, with its arguments, and brings its
/// answer back.
pub(crate) fn assert_iterator_forwards(
    handle: &mut dyn DocIdSetIterator,
    name: &str,
    calls: &Calls,
) {
    calls.borrow_mut().clear();
    let mut bits = FixedBitSet::new(8);
    handle.into_bit_set(100, &mut bits, 9).unwrap();
    assert!(bits.get(3), "{name}: the bit set the iterator wrote");
    let mut docs = [0; 4];
    assert_eq!(1, handle.into_array(200, &mut docs).unwrap());
    assert_eq!(41, docs[0]);
    assert_eq!(77, handle.doc_id_run_end().unwrap());
    assert_eq!(99, handle.cost());
    assert_eq!(
        vec![
            format!("{name}.into_bit_set(100, 9)"),
            format!("{name}.into_array(200, 4)"),
            format!("{name}.doc_id_run_end()"),
        ],
        *calls.borrow()
    );
}

/// [`assert_iterator_forwards`] for the methods of a two-phase handle and of
/// its approximation.
pub(crate) fn assert_two_phase_forwards(handle: &mut dyn TwoPhaseIterator, calls: &Calls) {
    assert_iterator_forwards(handle.approximation(), "approximation", calls);
    calls.borrow_mut().clear();
    assert!(handle.matches().unwrap());
    assert_eq!(55, handle.doc_id_run_end().unwrap());
    let mut bits = FixedBitSet::new(8);
    handle.into_bit_set(100, &mut bits, 9).unwrap();
    assert!(bits.get(5));
    handle.apply_mask(300, &mut bits, 7).unwrap();
    assert!(bits.get(6));
    assert_eq!(8.5, handle.match_cost());
    assert_eq!(
        vec![
            "two_phase.matches()",
            "two_phase.doc_id_run_end()",
            "two_phase.into_bit_set(100, 9)",
            "two_phase.apply_mask(300, 7)",
        ],
        *calls.borrow()
    );
}
