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

//! `AssertingScorer`'s views read the wrapped scorer live, as Java's anonymous
//! `FilterDocIdSetIterator` and `TwoPhaseIterator` do
//! (`AssertingScorer.java:155-285` of Lucene 10.6.1), `LuceneTestCase`'s
//! executor replaces a worker whose task throws, as JDK 25's
//! `ThreadPoolExecutor`, and the default time zone is the platform's outside a
//! class environment, as `TimeZone.getDefault()`.

use std::cell::Cell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::process::Command;
use std::rc::Rc;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use randomizedtesting::jdk::exception::Throwable;
use randomizedtesting::jdk::thread::{Thread, UncaughtExceptionHandler};
use rucene::error::Result;
use rucene::search::{DocIdSetIterator, Executor, Scorable, Scorer, TwoPhaseIterator};
use rucene_test_framework::jdk::executor_service::ExecutorService;
use rucene_test_framework::search::AssertingScorer;
use rucene_test_framework::util::lucene_test_case::LuceneTestCaseExecutor;
use rucene_test_framework::util::LuceneTestCase;

/// The document, cost and match cost a [`Fake`] answers, changed by a test
/// while the scorer is wrapped.
#[derive(Default)]
struct Knobs {
    doc: Cell<i32>,
    scorer_offset: Cell<i32>,
    cost: Cell<i64>,
    match_cost: Cell<f32>,
}

struct View(Rc<Knobs>);

impl DocIdSetIterator for View {
    fn doc_id(&self) -> i32 {
        self.0.doc.get()
    }

    fn next_doc(&mut self) -> Result<i32> {
        self.advance(self.0.doc.get() + 1)
    }

    fn advance(&mut self, target: i32) -> Result<i32> {
        self.0.doc.set(target);
        Ok(target)
    }

    fn cost(&self) -> i64 {
        self.0.cost.get()
    }
}

struct TwoPhase(View);

impl TwoPhaseIterator for TwoPhase {
    fn approximation(&mut self) -> &mut dyn DocIdSetIterator {
        &mut self.0
    }

    fn approximation_ref(&self) -> &dyn DocIdSetIterator {
        &self.0
    }

    fn matches(&mut self) -> Result<bool> {
        Ok(true)
    }

    fn match_cost(&self) -> f32 {
        self.0 .0.match_cost.get()
    }
}

/// A scorer whose `docID()` is its iterator's plus an offset.
struct Fake {
    iterator: View,
    two_phase: TwoPhase,
}

impl Scorable for Fake {
    fn score(&mut self) -> Result<f32> {
        Ok(1.0)
    }
}

impl Scorer for Fake {
    fn scorer_to_string(&self) -> String {
        "Fake!".to_string()
    }

    fn doc_id(&self) -> i32 {
        self.iterator.doc_id() + self.iterator.0.scorer_offset.get()
    }

    fn iterator(&mut self) -> &mut dyn DocIdSetIterator {
        &mut self.iterator
    }

    fn two_phase_iterator(&mut self) -> Option<&mut dyn TwoPhaseIterator> {
        Some(&mut self.two_phase)
    }

    fn get_max_score(&mut self, _up_to: i32) -> Result<f32> {
        Ok(1.0)
    }
}

fn wrapped() -> (Rc<Knobs>, Box<dyn Scorer>) {
    let knobs = Rc::new(Knobs::default());
    knobs.doc.set(-1);
    let scorer = AssertingScorer::wrap(
        Box::new(Fake {
            iterator: View(Rc::clone(&knobs)),
            two_phase: TwoPhase(View(Rc::clone(&knobs))),
        }),
        true,
        false,
    );
    (knobs, scorer)
}

/// `assert AssertingScorer.this.in.docID() == in.docID()`.
#[test]
fn an_iterator_off_its_scorers_document_fails() {
    let (knobs, mut scorer) = wrapped();
    assert_eq!(scorer.iterator().next_doc().unwrap(), 0);
    assert_eq!(scorer.iterator().doc_id(), 0);
    knobs.scorer_offset.set(1);
    let read = catch_unwind(AssertUnwindSafe(|| scorer.iterator().doc_id()));
    let next = scorer.iterator().next_doc();
    if cfg!(debug_assertions) {
        assert!(read.is_err(), "docID() asserts under -ea");
        assert!(next.is_err(), "nextDoc() asserts under -ea");
    } else {
        assert_eq!(read.unwrap(), 0);
        assert_eq!(next.unwrap(), 1);
    }
}

/// The views answer the wrapped scorer's values of now, not of the wrapping.
#[test]
fn wrapped_values_are_read_live() {
    let (knobs, mut scorer) = wrapped();
    knobs.cost.set(7);
    assert_eq!(scorer.iterator().cost(), 7);
    knobs.cost.set(9);
    assert_eq!(scorer.iterator().cost(), 9);
    knobs.match_cost.set(3.5);
    let two_phase = scorer.two_phase_iterator().expect("a two-phase scorer");
    assert_eq!(two_phase.match_cost(), 3.5);
    assert_eq!(two_phase.approximation().cost(), 9);
    knobs.match_cost.set(4.5);
    knobs.cost.set(11);
    assert_eq!(two_phase.match_cost(), 4.5);
    assert_eq!(two_phase.approximation().cost(), 11);
}

/// `"AssertingScorer(" + in + ")"`, which `QueryUtils` prints.
#[test]
fn the_string_form_names_the_wrapped_scorer() {
    assert_eq!(wrapped().1.scorer_to_string(), "AssertingScorer(Fake!)");
}

/// Records what reaches it.
struct Recorder(Mutex<Vec<(String, String)>>);

impl UncaughtExceptionHandler for Recorder {
    fn uncaught_exception(&self, t: &Thread, e: Throwable) {
        self.0.lock().unwrap().push((t.name(), e.to_string()));
    }

    fn class_name(&self) -> String {
        "Recorder".to_string()
    }
}

/// A task that names its thread, then throws.
fn report_and_throw(send: &mpsc::Sender<String>) {
    send.send(Thread::current().name()).unwrap();
    Throwable::new("java.lang.IllegalStateException", "boom").throw();
}

/// One thread, a task that throws, then an ordinary one: the exception reaches
/// the uncaught-exception handler once, and a new worker runs the second task.
#[test]
fn a_worker_whose_task_throws_is_replaced() {
    let recorder = Arc::new(Recorder(Mutex::new(Vec::new())));
    let previous = Thread::get_default_uncaught_exception_handler();
    Thread::set_default_uncaught_exception_handler(Some(
        Arc::clone(&recorder) as Arc<dyn UncaughtExceptionHandler>
    ));
    let executor = LuceneTestCaseExecutor::new(1);
    let (send, receive) = mpsc::channel();
    let first = send.clone();
    for task in [
        Box::new(move || report_and_throw(&first)) as Box<dyn FnOnce() + Send>,
        Box::new(move || send.send(Thread::current().name()).unwrap()),
    ] {
        assert!(executor.execute(task).is_ok());
    }
    let names: Vec<String> = (0..2)
        .map(|_| {
            receive
                .recv_timeout(Duration::from_secs(60))
                .expect("both tasks run")
        })
        .collect();
    executor.shutdown();
    assert!(matches!(
        executor.await_termination(Duration::from_secs(60)),
        Ok(true)
    ));
    // The dying worker reports after it is replaced.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while recorder.0.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    Thread::set_default_uncaught_exception_handler(previous);
    assert_ne!(names[0], names[1], "another thread runs the second task");
    assert_eq!(
        *recorder.0.lock().unwrap(),
        [(
            names[0].clone(),
            "java.lang.IllegalStateException: boom".to_string()
        )]
    );
}

const ZONE_CHILD: &str = "RUCENE_DEFAULT_ZONE_CHILD";

/// Outside a class environment the default is the zone `TZ` names. The zone is
/// read once per process, so a child process reads it.
#[test]
fn the_default_time_zone_is_the_platforms() {
    if std::env::var_os(ZONE_CHILD).is_some() {
        println!("zone={}", LuceneTestCase::get_default_time_zone().get_id());
        return;
    }
    for (tz, expected) in [
        ("Asia/Tokyo", "Asia/Tokyo"),
        (":America/New_York", "America/New_York"),
        ("No/Such", "GMT"),
    ] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "the_default_time_zone_is_the_platforms",
                "--nocapture",
            ])
            .env(ZONE_CHILD, "1")
            .env("TZ", tz)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            text.contains(&format!("zone={expected}\n")),
            "TZ={tz}: {text}"
        );
    }
}
