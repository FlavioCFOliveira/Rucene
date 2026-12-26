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

//! The members of `java.lang` the replicator tests use: interruptible waits,
//! `catch (Throwable t)`, `printStackTrace(System.out)` and
//! `Integer.parseInt`.
//!
//! An unchecked Java exception that leaves a method returning [`Result`] is
//! an `Err`, as a checked one is; `InterruptedException` is
//! [`LuceneErrorKind::Unchecked`](rucene::error::LuceneErrorKind::Unchecked)
//! of that class.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use randomizedtesting::jdk::exception::{Throwable, INTERRUPTED_EXCEPTION, RUNTIME_EXCEPTION};
use randomizedtesting::jdk::thread::Thread;
use randomizedtesting::jdk::{lang, system};
use rucene::error::{LuceneError, LuceneErrorKind, Result};
use rucene::util::print_stream::PrintStream;
use rucene_replicator::nrt::{Monitor, MonitorGuard};
use rucene_test_framework::util::java_exceptions::{java_class_name, java_throwable};

/// `Thread.sleep(millis)`.
///
/// # Errors
///
/// `InterruptedException` when the thread is interrupted, which clears its
/// flag.
pub fn sleep(millis: i64) -> Result<()> {
    Thread::try_sleep(millis).map_err(|ie| {
        LuceneError::unchecked_with_message(INTERRUPTED_EXCEPTION, ie.message().map(str::to_string))
    })
}

/// `object.wait()` in the monitor `guard` holds; as in Java, it may return
/// without a `notify`, and the caller checks its condition again.
///
/// **Divergence from Lucene 10.6.1 (the JDK).** A `notify` ends the wait at
/// once. The wait itself wakes every 10 ms to look for an interrupt
/// (`rucene::util::wait_interruptibly`), because `std`'s `Condvar` cannot be
/// interrupted, so an interrupt may end it up to 10 ms late.
///
/// # Errors
///
/// `InterruptedException` when the calling thread is interrupted, which
/// clears its flag.
pub fn wait(guard: &MonitorGuard<'_>) -> Result<()> {
    guard
        .wait()
        .map_err(|_| LuceneError::unchecked_with_message(INTERRUPTED_EXCEPTION, None))
}

/// A `java.lang.Thread` other threads [`join`](Self::join): as in Java, the
/// object's monitor is notified when the thread ends, and `join()` waits on
/// it.
pub struct JoinableThread {
    thread: Thread,
    monitor: Arc<Monitor>,
    ended: Arc<AtomicBool>,
}

/// Notifies the monitor of a thread when its body returns or panics.
struct NotifyEnd {
    monitor: Arc<Monitor>,
    ended: Arc<AtomicBool>,
}

impl Drop for NotifyEnd {
    fn drop(&mut self) {
        let monitor = self.monitor.synchronized();
        self.ended.store(true, Ordering::SeqCst);
        monitor.notify_all();
    }
}

impl JoinableThread {
    /// `new Thread(body)`.
    pub fn new(body: impl FnOnce() + Send + 'static) -> JoinableThread {
        JoinableThread::with_monitor(Arc::default(), body)
    }

    /// `new Thread(body)` for a class that extends `Thread` and synchronizes
    /// on itself: `monitor` is the monitor of the object.
    pub fn with_monitor(
        monitor: Arc<Monitor>,
        body: impl FnOnce() + Send + 'static,
    ) -> JoinableThread {
        let ended = Arc::new(AtomicBool::new(false));
        let end = NotifyEnd {
            monitor: Arc::clone(&monitor),
            ended: Arc::clone(&ended),
        };
        let thread = Thread::unnamed(move || {
            let _end = end;
            body();
        });
        JoinableThread {
            thread,
            monitor,
            ended,
        }
    }

    /// `setName(name)`.
    pub fn set_name(&self, name: impl Into<String>) {
        self.thread.set_name(name);
    }

    /// `setDaemon(on)`.
    pub fn set_daemon(&self, on: bool) {
        self.thread.set_daemon(on);
    }

    /// `start()`.
    pub fn start(&self) {
        self.thread.start();
    }

    /// `isAlive()`.
    pub fn is_alive(&self) -> bool {
        self.thread.is_alive()
    }

    /// `interrupt()`.
    pub fn interrupt(&self) {
        self.thread.interrupt();
    }

    /// `join()`. What ended the thread is not reported here: its uncaught
    /// exception handler has it, as in Java.
    ///
    /// # Errors
    ///
    /// `InterruptedException` when the calling thread is interrupted.
    pub fn join(&self) -> Result<()> {
        {
            let monitor = self.monitor.synchronized();
            while self.thread.is_alive() && !self.ended.load(Ordering::SeqCst) {
                wait(&monitor)?;
            }
        }
        // The body has ended: this waits for the thread to hand what ended it
        // to its handler and to terminate, which Java does before it notifies.
        let _ = self.thread.join();
        Ok(())
    }
}

impl fmt::Display for JoinableThread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.thread.fmt(f)
    }
}

/// `Thread.currentThread().setName(name)`, for the messages of the tests,
/// which read the emulated thread, and for those of the nodes, which read the
/// name `rucene_replicator::jdk` keeps.
pub fn set_current_thread_name(name: &str) {
    Thread::current().set_name(name);
    rucene_replicator::jdk::set_current_thread_name(name);
}

/// `System.out`, wherever `System.setOut` directs it.
struct SystemOut;

impl PrintStream for SystemOut {
    fn print(&self, s: &str) {
        system::out_print(s);
    }
}

/// `System.out`, as the `PrintStream` of a node.
pub fn system_out() -> Arc<dyn PrintStream> {
    Arc::new(SystemOut)
}

/// Whether `catch (InterruptedException ie)` catches `e`.
pub fn is_interrupted_exception(e: &LuceneError) -> bool {
    java_class_name(e) == INTERRUPTED_EXCEPTION
}

/// `new RuntimeException(message)`.
pub fn runtime_exception(message: impl Into<String>) -> LuceneError {
    LuceneError::unchecked(RUNTIME_EXCEPTION, message)
}

/// `new RuntimeException(message, cause)`.
pub fn runtime_exception_with_cause(
    message: impl Into<String>,
    cause: Option<Arc<LuceneError>>,
) -> LuceneError {
    LuceneErrorKind::Unchecked {
        class: RUNTIME_EXCEPTION,
        message: Some(message.into()),
        cause,
    }
    .into()
}

/// `try { body } catch (Throwable t) { ... }`: the body's value, or what it
/// threw, as an `Err` or as a panic.
///
/// # Errors
///
/// The throwable caught.
pub fn catch_throwable<T>(body: impl FnOnce() -> Result<T>) -> std::result::Result<T, Throwable> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(e)) => Err(java_throwable(&e)),
        Err(payload) => Err(Throwable::from_panic(payload)),
    }
}

/// `throw new RuntimeException(cause)` out of a `run()` method.
pub fn throw_runtime_exception(cause: Throwable) -> ! {
    Throwable::from_cause(RUNTIME_EXCEPTION, cause).throw()
}

/// `t.printStackTrace(System.out)`.
pub fn print_stack_trace(t: &Throwable) {
    system::out_println(&system::format_stack_trace(t));
}

/// `Integer.parseInt(s)`.
///
/// # Errors
///
/// `NumberFormatException`.
pub fn parse_int(s: &str) -> Result<i32> {
    lang::parse_int(s).ok_or_else(|| LuceneError::number_format_for_input_string(s, 10))
}

/// `Long.parseLong(s)`.
///
/// # Errors
///
/// `NumberFormatException`.
pub fn parse_long(s: &str) -> Result<i64> {
    lang::parse_long(s).ok_or_else(|| LuceneError::number_format_for_input_string(s, 10))
}

/// `String.valueOf(object)`: `null` for `None`.
pub fn string_value_of<T: std::fmt::Display>(object: Option<&T>) -> String {
    object.map_or_else(|| "null".to_string(), T::to_string)
}
