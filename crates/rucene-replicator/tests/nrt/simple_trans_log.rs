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
//! `lucene/replicator/src/test/org/apache/lucene/replicator/nrt/SimpleTransLog.java`.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use randomizedtesting::jdk::exception::{java_assert, java_assert_no_message};
use rucene::document::{Document, Store, StringField, TextField};
use rucene::error::{to_int_exact, LuceneError, LuceneErrorKind, Result};
use rucene::store::java_nio_file::{FileChannel, JavaIoException, OpenOption, Path, EOF_EXCEPTION};
use rucene::store::{ByteArrayDataInput, ByteBuffersDataOutput, DataInput, DataOutput};

use super::connection::Connection;
use super::node_process::NodeProcess;
use super::simple_primary_node;

/// `OP_ADD_DOCUMENT`.
const OP_ADD_DOCUMENT: u8 = 0;
/// `OP_UPDATE_DOCUMENT`.
const OP_UPDATE_DOCUMENT: u8 = 1;
/// `OP_DELETE_DOCUMENTS`.
const OP_DELETE_DOCUMENTS: u8 = 2;

/// The fields the monitor guards.
struct Buffers {
    /// `buffer`.
    buffer: ByteBuffersDataOutput,
    /// `intBuffer`, which `intByteBuffer` wraps.
    int_buffer: [u8; 4],
}

/// This is a stupid yet functional transaction log: it never fsync's, never
/// prunes, it's over-synchronized, it hard-wires id field name to "docid", can
/// only handle specific docs/fields used by this test, etc. It's just barely
/// enough to show how a translog could work on top of NRT replication to
/// guarantee no data loss when nodes crash.
///
/// Port of `SimpleTransLog` (`SimpleTransLog.java:43-251`). A public
/// `synchronized` method takes the lock of [`Buffers`]; the private ones it
/// calls take the guard's contents.
pub struct SimpleTransLog {
    /// `channel`.
    channel: Arc<dyn FileChannel>,
    buffers: Mutex<Buffers>,
}

impl SimpleTransLog {
    /// `SimpleTransLog(Path path)` (`SimpleTransLog.java:54`).
    ///
    /// # Errors
    ///
    /// The failure to create the file, which must not exist.
    pub fn new(path: &Path) -> Result<SimpleTransLog> {
        Ok(SimpleTransLog {
            channel: <dyn FileChannel>::open(
                path,
                &[OpenOption::Read, OpenOption::Write, OpenOption::CreateNew],
            )?,
            buffers: Mutex::new(Buffers {
                buffer: ByteBuffersDataOutput::new_resettable_instance(),
                int_buffer: [0; 4],
            }),
        })
    }

    fn synchronized(&self) -> MutexGuard<'_, Buffers> {
        self.buffers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `getNextLocation()` (`SimpleTransLog.java:60`).
    ///
    /// # Errors
    ///
    /// The channel's.
    pub fn get_next_location(&self) -> Result<i64> {
        let _monitor = self.synchronized();
        Ok(self.channel.position()?)
    }

    /// Appends an addDocument op.
    ///
    /// Port of `addDocument(String id, Document doc)`
    /// (`SimpleTransLog.java:65`).
    ///
    /// # Errors
    ///
    /// The channel's.
    pub fn add_document(&self, id: &str, doc: &Document) -> Result<i64> {
        let mut state = self.synchronized();
        java_assert_no_message(state.buffer.size() == 0);
        state.buffer.write_byte(OP_ADD_DOCUMENT)?;
        encode(&mut state.buffer, id, doc)?;
        self.flush_buffer(&mut state)
    }

    /// Appends an updateDocument op.
    ///
    /// Port of `updateDocument(String id, Document doc)`
    /// (`SimpleTransLog.java:73`).
    ///
    /// # Errors
    ///
    /// The channel's.
    pub fn update_document(&self, id: &str, doc: &Document) -> Result<i64> {
        let mut state = self.synchronized();
        java_assert_no_message(state.buffer.size() == 0);
        state.buffer.write_byte(OP_UPDATE_DOCUMENT)?;
        encode(&mut state.buffer, id, doc)?;
        self.flush_buffer(&mut state)
    }

    /// Appends a deleteDocuments op.
    ///
    /// Port of `deleteDocuments(String id)` (`SimpleTransLog.java:81`).
    ///
    /// # Errors
    ///
    /// The channel's.
    pub fn delete_documents(&self, id: &str) -> Result<i64> {
        let mut state = self.synchronized();
        java_assert_no_message(state.buffer.size() == 0);
        state.buffer.write_byte(OP_DELETE_DOCUMENTS)?;
        state.buffer.write_string(id)?;
        self.flush_buffer(&mut state)
    }

    /// Writes buffer to the file and returns the start position.
    ///
    /// Port of `flushBuffer()` (`SimpleTransLog.java:89`).
    fn flush_buffer(&self, state: &mut Buffers) -> Result<i64> {
        let pos = self.channel.position()?;
        let len = to_int_exact(state.buffer.size() as i64)?;
        let bytes = state.buffer.to_array_copy()?;
        state.buffer.reset()?;

        state.int_buffer = len.to_be_bytes();

        self.write_bytes_to_channel(&state.int_buffer)?;
        self.write_bytes_to_channel(&bytes)?;

        Ok(pos)
    }

    /// `writeBytesToChannel(ByteBuffer src)` (`SimpleTransLog.java:105`).
    fn write_bytes_to_channel(&self, src: &[u8]) -> Result<()> {
        let mut left = src.len();
        while left != 0 {
            left -= self.channel.write(&src[src.len() - left..])? as usize;
        }
        Ok(())
    }

    /// `readBytesFromChannel(long pos, ByteBuffer dest)`
    /// (`SimpleTransLog.java:112`): reads at `pos`, without moving the
    /// channel's position.
    fn read_bytes_from_channel(&self, mut pos: i64, dest: &mut [u8]) -> Result<()> {
        let start = pos;
        let end = pos + dest.len() as i64;
        while pos < end {
            let inc = self
                .channel
                .read_at(&mut dest[(pos - start) as usize..], pos)?;
            if inc < 0 {
                return Err(LuceneError::from(LuceneErrorKind::Io(
                    JavaIoException::new(EOF_EXCEPTION, None).into_io_error(),
                )));
            }
            pos += i64::from(inc);
        }
        Ok(())
    }

    /// Replays ops between start and end location against the provided writer.
    /// Can run concurrently with ongoing operations.
    ///
    /// Port of `replay(NodeProcess primary, long start, long end)`
    /// (`SimpleTransLog.java:128`).
    ///
    /// # Errors
    ///
    /// The channel's, the connection's, and `CorruptIndexException`.
    pub fn replay(&self, primary: &NodeProcess, start: i64, end: i64) -> Result<()> {
        Connection::with(primary.tcp_port, |c| {
            c.out.write_byte(simple_primary_node::CMD_INDEXING)?;
            let mut int_buffer = [0u8; 4];

            let mut pos = start;
            while pos < end {
                self.read_bytes_from_channel(pos, &mut int_buffer)?;
                pos += 4;
                let len = i32::from_be_bytes(int_buffer);

                let size = usize::try_from(len).map_err(|_| {
                    LuceneError::unchecked("java.lang.NegativeArraySizeException", len.to_string())
                })?;
                let mut bytes = vec![0u8; size];
                self.read_bytes_from_channel(pos, &mut bytes)?;
                pos += i64::from(len);

                let mut r#in = ByteArrayDataInput::empty();
                r#in.reset(&bytes);

                let op = r#in.read_byte()?;
                match op {
                    // We replay add as update:
                    0 => replay_add_document(c, primary, &mut r#in)?,

                    // We replay add as update:
                    1 => replay_add_document(c, primary, &mut r#in)?,

                    2 => replay_delete_documents(c, primary, &mut r#in)?,

                    _ => {
                        return Err(LuceneError::corrupt_index(
                            format!("invalid operation {}", op as i8),
                            r#in.to_java_string(),
                        ))
                    }
                }
            }
            java_assert_no_message(pos == end);
            c.out.write_byte(simple_primary_node::CMD_INDEXING_DONE)?;
            c.flush()?;
            c.r#in.read_byte()?;
            Ok(())
        })
    }

    /// `close()` (`SimpleTransLog.java:247`).
    ///
    /// # Errors
    ///
    /// The channel's.
    pub fn close(&self) -> Result<()> {
        let _monitor = self.synchronized();
        Ok(self.channel.close()?)
    }
}

/// `replayAddDocument(Connection c, NodeProcess primary, DataInput in)`
/// (`SimpleTransLog.java:180`).
fn replay_add_document(
    c: &mut Connection,
    primary: &NodeProcess,
    r#in: &mut dyn DataInput,
) -> Result<()> {
    let id = r#in.read_string()?;

    let mut doc = Document::new();
    doc.add(StringField::new("docid", id, Store::YES)?);

    let title = read_nullable_string(r#in)?;
    if let Some(title) = title {
        doc.add(StringField::new("title", title.clone(), Store::NO)?);
        doc.add(TextField::new("titleTokenized", title, Store::NO)?);
    }
    let body = read_nullable_string(r#in)?;
    if let Some(body) = body {
        doc.add(TextField::new("body", body, Store::NO)?);
    }
    let marker = read_nullable_string(r#in)?;
    if let Some(marker) = marker {
        doc.add(StringField::new("marker", marker, Store::YES)?);
    }

    // For both add and update originally, we use updateDocument to replay,
    // because the doc could in fact already be in the index:
    // nocomit what if this fails?
    //
    // (Lucene's comment; its code, kept here, sends an add.)
    primary.add_or_update_document(c, &doc, false)
}

/// `replayDeleteDocuments(Connection c, NodeProcess primary, DataInput in)`
/// (`SimpleTransLog.java:208`).
fn replay_delete_documents(
    c: &mut Connection,
    primary: &NodeProcess,
    r#in: &mut dyn DataInput,
) -> Result<()> {
    let id = r#in.read_string()?;
    // nocomit what if this fails?
    primary.delete_document(c, &id)
}

/// Encodes doc into buffer. NOTE: this is NOT general purpose! It only handles
/// the fields used in this test!
///
/// Port of `encode(String id, Document doc)` (`SimpleTransLog.java:219`).
fn encode(buffer: &mut ByteBuffersDataOutput, id: &str, doc: &Document) -> Result<()> {
    let docid = doc.get("docid");
    java_assert(Some(id) == docid.as_deref(), || {
        format!("id={id} vs docid={}", docid.as_deref().unwrap_or("null"))
    });
    buffer.write_string(id)?;
    write_nullable_string(buffer, doc.get("title"))?;
    write_nullable_string(buffer, doc.get("body"))?;
    write_nullable_string(buffer, doc.get("marker"))
}

/// `writeNullableString(String s)` (`SimpleTransLog.java:227`).
fn write_nullable_string(buffer: &mut ByteBuffersDataOutput, s: Option<String>) -> Result<()> {
    match s {
        None => buffer.write_byte(0),
        Some(s) => {
            buffer.write_byte(1)?;
            buffer.write_string(&s)
        }
    }
}

/// `readNullableString(DataInput in)` (`SimpleTransLog.java:236`).
fn read_nullable_string(r#in: &mut dyn DataInput) -> Result<Option<String>> {
    let b = r#in.read_byte()?;
    if b == 0 {
        Ok(None)
    } else if b == 1 {
        Ok(Some(r#in.read_string()?))
    } else {
        Err(LuceneError::corrupt_index(
            format!("invalid string lead byte {}", b as i8),
            r#in.to_java_string(),
        ))
    }
}
