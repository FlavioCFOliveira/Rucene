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
//! `lucene/replicator/src/test/org/apache/lucene/replicator/nrt/SimpleCopyJob.java`.

use std::any::Any;
use std::cmp::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rucene::error::{LuceneError, Result};
use rucene::store::{DataOutput, InputStreamDataInput};
use rucene::util::java_collections::JavaHashSet;
use rucene::util::java_fmt::format_fixed;
use rucene::util::{nano_time, IOUtils};
use rucene_replicator::jdk::{assertion_error, catch_throwable, try_finally, Field};
use rucene_replicator::nrt::copy_one_file::SharedDataInput;
use rucene_replicator::nrt::{
    copy_job, CopyJob, CopyJobCore, CopyOneFile, CopyState, FileMetaData, FileMetaDataMap,
    NodeCommunicationException, OnceDone, ReplicaNode,
};

use super::connection::Connection;
use super::java_lang::runtime_exception_with_cause;
use super::java_net::Socket;

/// Handles one set of files that need copying, either because we have a new
/// NRT point, or we are pre-copying merged files for merge warming.
///
/// Port of `SimpleCopyJob` (`SimpleCopyJob.java:33`).
pub struct SimpleCopyJob {
    core: CopyJobCore,
    /// `c`, whose output [`start`](CopyJob::start) writes.
    c: Mutex<Connection>,
    /// `c.in`, which the copy of each file shares. `Connection.in` does not
    /// buffer, so a second `InputStreamDataInput` over `c.sockIn` is the same
    /// stream.
    input: SharedDataInput,
    /// `c.s`: `c.close()` closes it, whoever uses `c`.
    s: Socket,
    /// `copyBuffer`.
    copy_buffer: Arc<Mutex<Vec<u8>>>,
    /// `copyState`, which may be `null`.
    copy_state: Option<Arc<CopyState>>,
    /// `iter`: the next index of `toCopy`, `None` before `start()`. Nothing
    /// changes the list after that.
    iter: Field<Option<usize>>,
}

impl SimpleCopyJob {
    /// `SimpleCopyJob(String reason, Connection c, CopyState copyState,
    /// SimpleReplicaNode dest, Map<String, FileMetaData> files, boolean
    /// highPriority, OnceDone onceDone)` (`SimpleCopyJob.java:41`).
    ///
    /// **Divergence from Lucene 10.6.1.** Java assigns `c` after the constructor
    /// of the superclass, so the `cancel` that a failure there makes does not
    /// close the connection; here it does (see [`Connection`]).
    ///
    /// # Errors
    ///
    /// Those of [`copy_job::init`].
    pub fn new(
        reason: &str,
        c: Connection,
        copy_state: Option<Arc<CopyState>>,
        dest: &Arc<dyn ReplicaNode>,
        files: Option<FileMetaDataMap>,
        high_priority: bool,
        once_done: Option<Arc<dyn OnceDone>>,
    ) -> Result<SimpleCopyJob> {
        let job = SimpleCopyJob {
            core: CopyJobCore::new(reason, files, dest, high_priority, once_done),
            input: Arc::new(Mutex::new(InputStreamDataInput::new(c.sock_in.clone()))),
            s: c.s.clone(),
            c: Mutex::new(c),
            copy_buffer: Arc::new(Mutex::new(vec![0; 65536])),
            copy_state,
            iter: Field::new(None),
        };
        copy_job::init(&job)?;
        dest.message(&format!("create SimpleCopyJob o{}", job.core.ord));
        Ok(job)
    }

    /// `c.in.readVLong()`.
    fn read_v_long(&self) -> Result<i64> {
        self.input
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .read_v_long()
    }

    fn connection(&self) -> MutexGuard<'_, Connection> {
        self.c.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `IOUtils.closeWhileHandlingException(c)`.
    fn close_connection_while_handling_exception(&self) -> Result<()> {
        IOUtils::close_while_handling_exception([Some(|| Ok(self.s.close()?))])
    }

    /// The names in `toCopy`, as `new HashSet<>()` holds them.
    fn names_to_copy(&self) -> JavaHashSet {
        let mut file_names = JavaHashSet::new();
        self.core.to_copy.with(|to_copy| {
            for (file_name, _) in to_copy.iter() {
                file_names.insert(file_name.clone());
            }
        });
        file_names
    }

    /// `new IllegalStateException("file " + name + ": meta data says length="
    /// + metaData.length() + " but c.in says " + len)`.
    fn wrong_length(name: &str, meta_data: &FileMetaData, len: i64) -> LuceneError {
        LuceneError::illegal_state(format!(
            "file {name}: meta data says length={} but c.in says {len}",
            meta_data.length()
        ))
    }

    /// The `try` block of `start()` (`SimpleCopyJob.java:62-105`).
    fn send_files_to_copy(&self) -> Result<()> {
        let core = &self.core;
        let current = core.current.get();
        let to_copy = core.to_copy.get();
        {
            let mut c = self.connection();

            // This means we resumed an already in-progress copy; we do this one first:
            if let Some(current) = &current {
                c.out.write_byte(0)?;
                c.out.write_string(&current.name)?;
                c.out.write_v_long(current.get_bytes_copied())?;
                core.tot_bytes
                    .with(|tot_bytes| *tot_bytes += current.meta_data.length());
            }

            for (file_name, meta_data) in &to_copy {
                let meta_data = meta_data.as_ref().ok_or_else(LuceneError::null_pointer)?;
                core.tot_bytes
                    .with(|tot_bytes| *tot_bytes += meta_data.length());
                c.out.write_byte(0)?;
                c.out.write_string(file_name)?;
                c.out.write_v_long(0)?;
            }
            c.out.write_byte(1)?;
            c.flush()?;
            c.s.shutdown_output()?;
        }

        if let Some(current) = &current {
            // Do this only at the end, after sending all requested files, so we don't deadlock due
            // to socket buffering waiting for primary to
            // send us this length:
            let len = self.read_v_long()?;
            if len != current.meta_data.length() {
                return Err(Self::wrong_length(&current.name, &current.meta_data, len));
            }
        }

        core.dest()?.message(&format!(
            "SimpleCopyJob.init: done start files count={} totBytes={}",
            to_copy.len(),
            core.tot_bytes.get()
        ));
        Ok(())
    }

    /// Do an iota of work; returns true if all copying is done.
    ///
    /// Port of `visit()` (`SimpleCopyJob.java:184`).
    ///
    /// # Errors
    ///
    /// The connection's, those of [`CopyOneFile::visit`], and
    /// `IllegalStateException` when the primary announces another length than
    /// the meta data.
    pub fn visit(&self) -> Result<bool> {
        let _monitor = self.synchronized();
        let core = &self.core;
        if core.exc.get().is_some() {
            // We were externally cancelled:
            return Ok(true);
        }

        let current = match core.current.get() {
            Some(current) => current,
            None => {
                let next = self.iter.get().ok_or_else(LuceneError::null_pointer)?;
                let Some((file_name, meta_data)) =
                    core.to_copy.with(|to_copy| to_copy.get(next).cloned())
                else {
                    self.s.close()?;
                    return Ok(true);
                };

                self.iter.set(Some(next + 1));
                let len = self.read_v_long()?;
                let meta_data = meta_data.ok_or_else(LuceneError::null_pointer)?;
                if len != meta_data.length() {
                    return Err(Self::wrong_length(&file_name, &meta_data, len));
                }
                let current = Arc::new(CopyOneFile::new(
                    Arc::clone(&self.input),
                    &core.dest()?,
                    &file_name,
                    Some(meta_data),
                    Arc::clone(&self.copy_buffer),
                )?);
                core.current.set(Some(Arc::clone(&current)));
                current
            }
        };

        if current.visit()? {
            // This file is done copying
            core.copied_files
                .with(|copied| copied.put(current.name.clone(), current.tmp_name.clone()));
            core.tot_bytes_copied
                .with(|copied| *copied += current.get_bytes_copied());
            let (tot_bytes_copied, tot_bytes) = (core.tot_bytes_copied.get(), core.tot_bytes.get());
            if cfg!(debug_assertions) && tot_bytes_copied > tot_bytes {
                return Err(assertion_error(format!(
                    "totBytesCopied={tot_bytes_copied} totBytes={tot_bytes}"
                )));
            }
            core.current.set(None);
            return Ok(false);
        }

        Ok(false)
    }
}

/// `(SimpleCopyJob) other`.
fn simple(other: &dyn CopyJob) -> &SimpleCopyJob {
    other
        .as_any()
        .downcast_ref()
        .expect("INVARIANT: a SimpleReplicaNode builds only SimpleCopyJobs")
}

impl CopyJob for SimpleCopyJob {
    fn copy_job_core(&self) -> &CopyJobCore {
        &self.core
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    /// `start()` (`SimpleCopyJob.java:57`).
    fn start(&self) -> Result<()> {
        let _monitor = self.synchronized();
        if self.iter.get().is_none() {
            self.iter.set(Some(0));

            // Send all file names / offsets up front to avoid ping-ping latency:
            if let Err(t) = catch_throwable(|| self.send_files_to_copy()) {
                let t = Arc::new(t);
                self.cancel("exc during start", Some(Arc::clone(&t)))?;
                return Err(NodeCommunicationException::new("exc during start", t).into());
            }
            Ok(())
        } else {
            Err(LuceneError::illegal_state("already started"))
        }
    }

    /// `getTotalBytesCopied()` (`SimpleCopyJob.java:116`).
    fn get_total_bytes_copied(&self) -> i64 {
        self.core.tot_bytes_copied.get()
    }

    /// `getFileNamesToCopy()` (`SimpleCopyJob.java:121`).
    fn get_file_names_to_copy(&self) -> Vec<String> {
        self.names_to_copy().iter().cloned().collect()
    }

    /// `getFileNames()` (`SimpleCopyJob.java:130`).
    fn get_file_names(&self) -> Vec<String> {
        match &self.core.files {
            Some(files) => files.keys().cloned().collect(),
            None => Vec::new(),
        }
    }

    /// Higher priority and then "first come first serve" order.
    ///
    /// Port of `compareTo(CopyJob _other)` (`SimpleCopyJob.java:136`).
    fn compare_to(&self, other: &dyn CopyJob) -> Ordering {
        let other = simple(other);
        if self.core.high_priority != other.core.high_priority {
            if self.core.high_priority {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        } else {
            self.core.ord.cmp(&other.core.ord)
        }
    }

    /// `finish()` (`SimpleCopyJob.java:150`).
    fn finish(&self) -> Result<()> {
        let core = &self.core;
        let dest = core.dest()?;
        // `copiedFiles.entrySet()`.
        let copied_files: Vec<(String, String)> = core.copied_files.with(|copied| {
            copied
                .iter()
                .map(|(name, tmp)| (name.clone(), tmp.clone()))
                .collect()
        });
        dest.message(&format!(
            "top: file copy done; took {} msec to copy {} bytes; now rename {} tmp files",
            format_fixed((nano_time() - core.start_ns) as f64 / 1_000_000.0, 1),
            core.tot_bytes_copied.get(),
            copied_files.len()
        ));

        // NOTE: if any of the files we copied overwrote a file in the current commit point, we
        // (ReplicaNode) removed the commit point up
        // front so that the commit is not corrupt.  This way if we hit exc here, or if we crash
        // here, we won't leave a corrupt commit in
        // the index:
        for (file_name, tmp_file_name) in &copied_files {
            if dest.is_verbose_files() {
                dest.message(&format!("rename file {tmp_file_name} to {file_name}"));
            }

            // NOTE: if this throws exception, then some files have been moved to their true names,
            // and others are leftover .tmp files.  I don't
            // think heroic exception handling is necessary (no harm will come, except some leftover
            // files),  nor warranted here (would make the
            // code more complex, for the exceptional cases when something is wrong w/ your IO
            // system):
            dest.node_core().dir.rename(tmp_file_name, file_name)?;
        }

        core.copied_files.with(|copied| copied.clear());
        Ok(())
    }

    /// `newCopyOneFile(CopyOneFile prev)` (`SimpleCopyJob.java:226`).
    fn new_copy_one_file(&self, prev: &CopyOneFile) -> Arc<CopyOneFile> {
        Arc::new(CopyOneFile::transfer(prev, Arc::clone(&self.input)))
    }

    /// `transferAndCancel(CopyJob prevJob)` (`SimpleCopyJob.java:231`).
    fn transfer_and_cancel(&self, prev_job: &dyn CopyJob) -> Result<()> {
        let _monitor = self.synchronized();
        try_finally(
            || copy_job::transfer_and_cancel(self, prev_job),
            || simple(prev_job).close_connection_while_handling_exception(),
        )
    }

    /// `cancel(String reason, Throwable exc)` (`SimpleCopyJob.java:240`).
    fn cancel(&self, reason: &str, exc: Option<Arc<LuceneError>>) -> Result<()> {
        let _monitor = self.synchronized();
        try_finally(
            || copy_job::cancel(self, reason, exc),
            || self.close_connection_while_handling_exception(),
        )
    }

    /// `getFailed()` (`SimpleCopyJob.java:249`).
    fn get_failed(&self) -> bool {
        self.core.exc.get().is_some()
    }

    /// `toString()` (`SimpleCopyJob.java:254`).
    fn to_java_string(&self) -> String {
        let core = &self.core;
        format!(
            "SimpleCopyJob(ord={} {} highPriority={} files count={} bytesCopied={} (of {}) \
             filesCopied={})",
            core.ord,
            core.reason,
            core.high_priority,
            core.files.as_ref().map_or(0, |files| files.len()),
            core.tot_bytes_copied.get(),
            core.tot_bytes.get(),
            core.copied_files.with(|copied| copied.len())
        )
    }

    /// `runBlocking()` (`SimpleCopyJob.java:273`).
    fn run_blocking(&self) -> Result<()> {
        while !self.visit()? {}

        if self.get_failed() {
            return Err(runtime_exception_with_cause(
                format!(
                    "copy failed: {}",
                    self.core
                        .cancel_reason
                        .get()
                        .unwrap_or_else(|| "null".to_string())
                ),
                self.core.exc.get(),
            ));
        }
        Ok(())
    }

    /// `getCopyState()` (`SimpleCopyJob.java:282`).
    fn get_copy_state(&self) -> Option<Arc<CopyState>> {
        self.copy_state.clone()
    }

    /// `conflicts(CopyJob _other)` (`SimpleCopyJob.java:287`).
    fn conflicts(&self, other: &dyn CopyJob) -> bool {
        let _monitor = self.synchronized();
        let files_to_copy = self.names_to_copy();

        let other = simple(other);
        let _other_monitor = other.synchronized();
        other.core.to_copy.with(|to_copy| {
            to_copy
                .iter()
                .any(|(file_name, _)| files_to_copy.contains(file_name))
        })
    }
}
