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
//! `lucene/replicator/src/test/org/apache/lucene/replicator/nrt/Connection.java`.

use std::io::Write;

use rucene::error::Result;
use rucene::store::{InputStreamDataInput, OutputStreamDataOutput};
use rucene::util::nano_time;
use rucene_test_framework::util::java_exceptions;

use super::java_net::{BufferedOutputStream, Socket, SocketInputStream};

/// Simple point-to-point TCP connection.
///
/// Port of `Connection` (`Connection.java:32-59`).
///
/// **Divergence from Lucene 10.6.1.** A connection that no code closes, for
/// example after a failure in `SimpleReplicaNode.newCopyJob`, ends when its
/// last reference is dropped; in Java it stays open until the garbage
/// collector frees it.
pub struct Connection {
    /// `in`.
    pub r#in: InputStreamDataInput<SocketInputStream>,
    /// `out`, which writes through [`bos`](Self::bos).
    pub out: OutputStreamDataOutput<BufferedOutputStream>,
    /// `sockIn`, which [`in`](Self::in) reads.
    pub sock_in: SocketInputStream,
    /// `bos`.
    pub bos: BufferedOutputStream,
    /// `s`.
    pub s: Socket,
    /// `destTCPPort`.
    pub dest_tcp_port: i32,
    /// `lastKeepAliveNS`.
    pub last_keep_alive_ns: i64,
}

impl Connection {
    /// `Connection(int tcpPort)` (`Connection.java:41`).
    ///
    /// # Errors
    ///
    /// The `ConnectException` of a port nothing listens on.
    pub fn new(tcp_port: i32) -> Result<Connection> {
        let last_keep_alive_ns = nano_time();
        let s = Socket::connect_loopback(tcp_port)?;
        s.set_so_timeout(30000)?;
        let sock_in = s.get_input_stream();
        let bos = BufferedOutputStream::new(s.get_output_stream());
        Ok(Connection {
            r#in: InputStreamDataInput::new(sock_in.clone()),
            out: OutputStreamDataOutput::new(bos.clone()),
            sock_in,
            bos,
            s,
            dest_tcp_port: tcp_port,
            last_keep_alive_ns,
        })
    }

    /// `try (Connection c = new Connection(tcpPort)) { body }`.
    ///
    /// # Errors
    ///
    /// The failure to connect, else the body's, else the close's.
    pub fn with<T>(tcp_port: i32, body: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        java_exceptions::try_with(Connection::new(tcp_port)?, |c| c.close(), body)
    }

    /// `flush()` (`Connection.java:51`).
    ///
    /// # Errors
    ///
    /// The failure of the write.
    pub fn flush(&mut self) -> Result<()> {
        Ok(self.bos.flush()?)
    }

    /// `close()` (`Connection.java:55`): what was not flushed is lost.
    ///
    /// # Errors
    ///
    /// The failure of the close.
    pub fn close(&self) -> Result<()> {
        Ok(self.s.close()?)
    }
}
