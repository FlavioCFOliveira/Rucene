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

//! The readers close their input when they fail to read it, whether the
//! failure is an error or a panic, the port's form of an unchecked throwable:
//! Java closes it in a `finally` or a try-with-resources.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use rucene::codecs::{FieldInfosFormat, LiveDocsFormat, SegmentInfoFormat, SegmentReadState};
use rucene::error::{LuceneError, Result};
use rucene::index::{FieldInfos, SegmentCommitInfo};
use rucene::store::{
    BufferedChecksumIndexInput, DataInput, Directory, IOContext, IndexInput, IndexOutput, Lock,
    DEFAULT_IO_CONTEXT,
};

use super::fields_reader::SimpleTextFieldsReader;
use super::knn_vectors_reader::SimpleTextKnnVectorsReader;
use super::points_reader::SimpleTextPointsReader;
use super::test_support::{directory, segment_info, write_file};
use super::{SimpleTextFieldInfosFormat, SimpleTextLiveDocsFormat, SimpleTextSegmentInfoFormat};

/// An input that cannot be read, and counts how often the one that was opened,
/// not a clone, is closed.
struct UnreadableInput {
    panics: bool,
    closed: Option<Arc<AtomicUsize>>,
}

impl UnreadableInput {
    fn fail<T>(&self) -> Result<T> {
        if self.panics {
            panic!("unreadable input");
        }
        Err(std::io::Error::other("unreadable input").into())
    }
}

impl DataInput for UnreadableInput {
    fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
        "UnreadableInput".into()
    }

    fn read_byte(&mut self) -> Result<u8> {
        self.fail()
    }

    fn read_bytes(&mut self, _b: Option<&mut [u8]>, _offset: usize, _len: usize) -> Result<()> {
        self.fail()
    }

    fn skip_bytes(&mut self, _num_bytes: i64) -> Result<()> {
        self.fail()
    }
}

impl IndexInput for UnreadableInput {
    fn close(&mut self) -> Result<()> {
        if let Some(closed) = &self.closed {
            closed.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    fn file_pointer(&self) -> Result<i64> {
        Ok(0)
    }

    fn length(&self) -> i64 {
        1 << 20
    }

    fn seek(&mut self, _pos: i64) -> Result<()> {
        Ok(())
    }

    fn slice(&self, _description: &str, _offset: i64, _length: i64) -> Result<Box<dyn IndexInput>> {
        self.clone_input()
    }

    fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
        Ok(Box::new(Self {
            panics: self.panics,
            closed: None,
        }))
    }

    fn resource_description(&self) -> &str {
        "UnreadableInput"
    }
}

/// A directory whose files that end in `suffix` cannot be read.
struct UnreadableDirectory {
    inner: Arc<dyn Directory>,
    suffix: &'static str,
    panics: bool,
    closed: Arc<AtomicUsize>,
}

impl Directory for UnreadableDirectory {
    fn list_all(&self) -> Result<Vec<String>> {
        self.inner.list_all()
    }

    fn delete_file(&self, name: &str) -> Result<()> {
        self.inner.delete_file(name)
    }

    fn file_length(&self, name: &str) -> Result<i64> {
        self.inner.file_length(name)
    }

    fn create_output(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
        self.inner.create_output(name, context)
    }

    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        self.inner.create_temp_output(prefix, suffix, context)
    }

    fn sync(&self, names: &[&str]) -> Result<()> {
        self.inner.sync(names)
    }

    fn sync_metadata(&self) -> Result<()> {
        self.inner.sync_metadata()
    }

    fn rename(&self, source: &str, dest: &str) -> Result<()> {
        self.inner.rename(source, dest)
    }

    fn open_input(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
        if name.ends_with(self.suffix) {
            return Ok(Box::new(UnreadableInput {
                panics: self.panics,
                closed: Some(Arc::clone(&self.closed)),
            }));
        }
        self.inner.open_input(name, context)
    }

    fn open_checksum_input(&self, name: &str) -> Result<Box<BufferedChecksumIndexInput>> {
        let input = self.open_input(name, &*DEFAULT_IO_CONTEXT)?;
        Ok(Box::new(BufferedChecksumIndexInput::new(input)))
    }

    fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
        self.inner.obtain_lock(name)
    }

    fn close(&self) -> Result<()> {
        self.inner.close()
    }

    fn get_pending_deletions(&self) -> Result<std::collections::HashSet<String>> {
        self.inner.get_pending_deletions()
    }
}

/// Runs `open` over a directory whose files that end in `suffix` fail to be
/// read, with an error and then with a panic, and checks that the input is
/// closed once and the failure is reported as it was raised.
fn check(suffix: &'static str, open: impl Fn(&Arc<dyn Directory>) -> Result<()>) {
    for panics in [false, true] {
        let inner = directory();
        write_file(
            inner.as_ref(),
            "_0.dii",
            &["field count 1", "  field fp name f", "  field fp 0"],
            true,
        );
        let closed = Arc::new(AtomicUsize::new(0));
        let dir: Arc<dyn Directory> = Arc::new(UnreadableDirectory {
            inner,
            suffix,
            panics,
            closed: Arc::clone(&closed),
        });
        let case = format!("{suffix}, panics: {panics}");
        match catch_unwind(AssertUnwindSafe(|| open(&dir))) {
            Ok(Ok(())) => panic!("{case}: no failure"),
            Ok(Err(error)) => {
                assert!(!panics, "{case}: {error}");
                assert!(is_read_failure(&error), "{case}: {error}");
            }
            Err(payload) => {
                assert!(panics, "{case}: panicked");
                assert_eq!(
                    payload.downcast_ref::<&str>(),
                    Some(&"unreadable input"),
                    "{case}"
                );
            }
        }
        assert_eq!(closed.load(Ordering::SeqCst), 1, "{case}: closed once");
    }
}

fn is_read_failure(error: &LuceneError) -> bool {
    error.to_string().contains("unreadable input")
}

/// Opens a reader over a [`SegmentReadState`] of `dir`.
fn with_state(
    dir: &Arc<dyn Directory>,
    open: impl FnOnce(&SegmentReadState<'_>) -> Result<()>,
) -> Result<()> {
    let info = segment_info(dir, "_0", 1);
    let infos = FieldInfos::new(Vec::new())?;
    open(&SegmentReadState::new(
        Arc::clone(dir),
        &info,
        &infos,
        &*DEFAULT_IO_CONTEXT,
    ))
}

/// `SimpleTextPointsReader.java:73-102`: the index, then the data.
#[test]
fn the_points_reader_closes_its_inputs() {
    for suffix in [".dii", ".dim"] {
        check(suffix, |dir| {
            with_state(dir, |state| SimpleTextPointsReader::new(state).map(drop))
        });
    }
}

/// `SimpleTextFieldsReader.java:82-91`.
#[test]
fn the_fields_reader_closes_its_input() {
    check(".pst", |dir| {
        with_state(dir, |state| SimpleTextFieldsReader::new(state).map(drop))
    });
}

/// `SimpleTextKnnVectorsReader.java:82-114`.
#[test]
fn the_vectors_reader_closes_its_metadata() {
    check(".gri", |dir| {
        with_state(dir, |state| {
            SimpleTextKnnVectorsReader::new(state).map(drop)
        })
    });
}

/// `SimpleTextLiveDocsFormat.java:62-90`.
#[test]
fn the_live_docs_reader_closes_its_input() {
    check(".liv", |dir| {
        let info = SegmentCommitInfo::new(segment_info(dir, "_0", 1), 1, 0, 1, -1, -1, [0u8; 16])?;
        SimpleTextLiveDocsFormat::new()
            .read_live_docs(dir.as_ref(), &info, &*DEFAULT_IO_CONTEXT)
            .map(drop)
    });
}

/// `SimpleTextFieldInfosFormat.java:88-218`.
#[test]
fn the_field_infos_reader_closes_its_input() {
    check(".inf", |dir| {
        SimpleTextFieldInfosFormat::new()
            .read(
                dir.as_ref(),
                &segment_info(dir, "_0", 1),
                "",
                &*DEFAULT_IO_CONTEXT,
            )
            .map(drop)
    });
}

/// `SimpleTextSegmentInfoFormat.java:82-226`.
#[test]
fn the_segment_info_reader_closes_its_input() {
    check(".si", |dir| {
        SimpleTextSegmentInfoFormat::new()
            .read(Arc::clone(dir), "_0", &[0u8; 16], &*DEFAULT_IO_CONTEXT)
            .map(drop)
    });
}
