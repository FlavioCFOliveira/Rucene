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

//! Port of
//! `lucene/replicator/src/test/org/apache/lucene/replicator/nrt/Jobs.java`.

use std::sync::{Arc, Weak};

use randomizedtesting::jdk::exception::java_assert_no_message;
use rucene::error::{LuceneError, LuceneErrorKind, Result};
use rucene_replicator::jdk::{catch_throwable, java_to_string, Field};
use rucene_replicator::nrt::{CopyJob, Monitor, Node};
use rucene_test_framework::util::java_exceptions::{java_throwable, rethrow_java};

use super::java_lang::{print_stack_trace, set_current_thread_name, wait, JoinableThread};
use super::java_util::PriorityQueue;
use super::simple_copy_job::SimpleCopyJob;

/// Runs CopyJob(s) in background thread; each ReplicaNode has an instance of
/// this running. At a given there could be one NRT copy job running, and
/// multiple pre-warm merged segments jobs.
///
/// Port of `Jobs` (`Jobs.java:29`). Java's class is itself the thread; here it
/// holds it, and both use one monitor, which `launch` and `close` notify and
/// `join` waits on.
pub struct Jobs {
    thread: JoinableThread,
    /// The monitor of the Java object.
    monitor: Arc<Monitor>,
    /// `queue`.
    queue: Field<PriorityQueue<Arc<dyn CopyJob>>>,
    /// `node`.
    ///
    /// **Divergence from Lucene 10.6.1.** The reference is weak, because the
    /// node holds its jobs (Java's garbage collector frees the cycle): a
    /// message after the node is dropped is not printed.
    node: Weak<dyn Node>,
    /// `finish`.
    finish: Field<bool>,
}

/// `(SimpleCopyJob) job`.
fn simple(job: &Arc<dyn CopyJob>) -> &SimpleCopyJob {
    job.as_any()
        .downcast_ref()
        .expect("INVARIANT: a SimpleReplicaNode launches only SimpleCopyJobs")
}

/// `job.onceDone.run(job)`.
fn run_once_done(job: &Arc<dyn CopyJob>) -> Result<()> {
    job.copy_job_core()
        .once_done
        .as_ref()
        .ok_or_else(LuceneError::null_pointer)?
        .run(job)
}

/// `t.printStackTrace(System.out)`.
fn print_trace(t: &LuceneError) {
    print_stack_trace(&java_throwable(t));
}

impl Jobs {
    /// `Jobs(Node node)` (`Jobs.java:35`): the thread is not started.
    pub fn new(node: Weak<dyn Node>) -> Arc<Jobs> {
        Arc::new_cyclic(|this: &Weak<Jobs>| {
            let this = Weak::clone(this);
            let monitor = Arc::new(Monitor::new());
            Jobs {
                thread: JoinableThread::with_monitor(Arc::clone(&monitor), move || {
                    if let Some(this) = this.upgrade() {
                        this.run();
                    }
                }),
                monitor,
                queue: Field::new(PriorityQueue::new(|a, b| a.compare_to(&**b))),
                node,
                finish: Field::new(false),
            }
        })
    }

    /// The thread, to name it and start it.
    pub fn thread(&self) -> &JoinableThread {
        &self.thread
    }

    /// `node.message(message)`.
    fn message(&self, message: &str) {
        if let Some(node) = self.node.upgrade() {
            node.message(message);
        }
    }

    /// Returns null if we are closing, else, returns the top job or waits for
    /// one to arrive if the queue is empty.
    ///
    /// Port of `getNextJob()` (`Jobs.java:45`).
    fn get_next_job(&self) -> Result<Option<Arc<dyn CopyJob>>> {
        let monitor = self.monitor.synchronized();
        loop {
            if self.finish.get() {
                return Ok(None);
            } else if self.queue.with(|queue| queue.is_empty()) {
                wait(&monitor).map_err(LuceneError::runtime_exception)?;
            } else {
                return Ok(self.queue.with(PriorityQueue::poll));
            }
        }
    }

    /// `run()` (`Jobs.java:62`).
    fn run(&self) {
        loop {
            let top_job = self.get_next_job().unwrap_or_else(|e| rethrow_java(e));
            let Some(top_job) = top_job else {
                java_assert_no_message(self.finish.get());
                break;
            };

            set_current_thread_name(&format!("jobs o{}", top_job.copy_job_core().ord));

            // `assert topJob != null` holds by type.

            let result = match catch_throwable(|| simple(&top_job).visit()) {
                Ok(result) => result,
                Err(t) => {
                    if !matches!(t.kind(), LuceneErrorKind::AlreadyClosed { .. }) {
                        self.message(&format!(
                            "exception during job.visit job={}; now cancel",
                            top_job.to_java_string()
                        ));
                        print_trace(&t);
                    } else {
                        self.message(&format!(
                            "AlreadyClosedException during job.visit job={}; now cancel",
                            top_job.to_java_string()
                        ));
                    }
                    let t = Arc::new(t);
                    if let Err(t2) = catch_throwable(|| {
                        top_job.cancel("unexpected exception in visit", Some(Arc::clone(&t)))
                    }) {
                        self.message(&format!(
                            "ignore exception calling cancel: {}",
                            java_to_string(&t2)
                        ));
                        print_trace(&t2);
                    }
                    if let Err(t2) = catch_throwable(|| run_once_done(&top_job)) {
                        self.message(&format!(
                            "ignore exception calling OnceDone: {}",
                            java_to_string(&t2)
                        ));
                        print_trace(&t2);
                    }
                    continue;
                }
            };

            if !result {
                // Job isn't done yet; put it back:
                let _monitor = self.monitor.synchronized();
                self.queue.with(|queue| queue.offer(top_job));
            } else {
                // Job finished, now notify caller:
                if let Err(t) = catch_throwable(|| run_once_done(&top_job)) {
                    self.message(&format!(
                        "ignore exception calling OnceDone: {}",
                        java_to_string(&t)
                    ));
                    print_trace(&t);
                }
            }
        }

        self.message("top: jobs now exit run thread");

        let _monitor = self.monitor.synchronized();
        // Gracefully cancel any jobs we didn't finish:
        while let Some(job) = self.queue.with(PriorityQueue::poll) {
            self.message(&format!(
                "top: Jobs: now cancel job={}",
                job.to_java_string()
            ));
            if let Err(t) = catch_throwable(|| job.cancel("jobs closing", None)) {
                self.message("ignore exception calling cancel");
                print_trace(&t);
            }
            if let Err(t) = catch_throwable(|| run_once_done(&job)) {
                self.message("ignore exception calling OnceDone");
                print_trace(&t);
            }
        }
    }

    /// `launch(CopyJob job)` (`Jobs.java:138`).
    ///
    /// # Errors
    ///
    /// `AlreadyClosedException` (`closed`) once [`close`](Self::close) was
    /// called.
    pub fn launch(&self, job: Arc<dyn CopyJob>) -> Result<()> {
        let monitor = self.monitor.synchronized();
        if !self.finish.get() {
            self.queue.with(|queue| queue.offer(job));
            monitor.notify();
            Ok(())
        } else {
            Err(LuceneError::already_closed("closed"))
        }
    }

    /// Cancels any existing jobs that are copying the same file names as this
    /// one.
    ///
    /// Port of `cancelConflictingJobs(CopyJob newJob)` (`Jobs.java:148`).
    ///
    /// # Errors
    ///
    /// Those of [`CopyJob::cancel`].
    #[expect(dead_code, reason = "no code of Lucene 10.6.1 calls it")]
    pub fn cancel_conflicting_jobs(&self, new_job: &dyn CopyJob) -> Result<()> {
        let _monitor = self.monitor.synchronized();
        let jobs: Vec<_> = self.queue.with(|queue| queue.iter().cloned().collect());
        for job in jobs {
            if job.conflicts(new_job) {
                self.message(&format!(
                    "top: now cancel existing conflicting job={} due to newJob={}",
                    job.to_java_string(),
                    new_job.to_java_string()
                ));
                job.cancel("conflicts with new job", None)?;
            }
        }
        Ok(())
    }

    /// `close()` (`Jobs.java:159`): `join()` releases the monitor while it
    /// waits, so the thread can enter it to cancel the jobs left.
    ///
    /// # Errors
    ///
    /// `RuntimeException` when the calling thread is interrupted.
    pub fn close(&self) -> Result<()> {
        let monitor = self.monitor.synchronized();
        self.finish.set(true);
        monitor.notify();
        self.thread.join().map_err(LuceneError::runtime_exception)
    }
}
