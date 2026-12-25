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

//! The members of `java.net` and `java.io` the replicator tests use and
//! `std::net` lacks: a socket whose `close()` ends the whole connection, a
//! server socket whose `close()` wakes `accept()`, `InputStream.available()`,
//! and buffered streams that several holders share.
//!
//! Every handle here is a cheap clone of one shared object, as a Java
//! reference is; no socket is duplicated in the system (`try_clone`).

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

use rucene::error::{LuceneError, Result};
use rucene::store::java_nio_file::JavaIoException;
use rucene_test_framework::util::java_exceptions::java_class_name;

/// `java.net.SocketException`.
pub const SOCKET_EXCEPTION: &str = "java.net.SocketException";
/// `java.net.ConnectException`, a `SocketException`.
pub const CONNECT_EXCEPTION: &str = "java.net.ConnectException";
/// `java.net.SocketTimeoutException`, not a `SocketException`.
pub const SOCKET_TIMEOUT_EXCEPTION: &str = "java.net.SocketTimeoutException";

/// `BufferedOutputStream.DEFAULT_MAX_BUFFER_SIZE`.
const DEFAULT_BUFFER_SIZE: usize = 8192;

/// How often a blocked [`ServerSocket::accept`] looks for a connection or a
/// close.
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(1);

/// `new <class>(message)`.
fn exception(class: &'static str, message: impl Into<String>) -> io::Error {
    JavaIoException::new(class, Some(message.into())).into_io_error()
}

/// `new SocketException("Socket closed")`.
fn socket_closed() -> io::Error {
    exception(SOCKET_EXCEPTION, "Socket closed")
}

/// The exception the JDK's socket implementation throws for `error`.
fn to_java(error: io::Error) -> io::Error {
    match error.kind() {
        // The callers retry it, as the JDK does.
        io::ErrorKind::Interrupted => error,
        io::ErrorKind::ConnectionRefused => exception(CONNECT_EXCEPTION, "Connection refused"),
        io::ErrorKind::ConnectionReset => exception(SOCKET_EXCEPTION, "Connection reset"),
        io::ErrorKind::BrokenPipe => exception(SOCKET_EXCEPTION, "Broken pipe"),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
            exception(SOCKET_TIMEOUT_EXCEPTION, "Read timed out")
        }
        _ => exception(SOCKET_EXCEPTION, error.to_string()),
    }
}

/// Whether `catch (SocketException e)` catches `e`.
pub fn is_socket_exception(e: &LuceneError) -> bool {
    let class = java_class_name(e);
    class == SOCKET_EXCEPTION || class == CONNECT_EXCEPTION
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct SocketInner {
    /// The connection; `None` once closed. A read or a write in progress
    /// holds its own reference, never the lock.
    stream: RwLock<Option<Arc<TcpStream>>>,
    /// `NioSocketImpl.connectionReset`: a reset [`SocketInputStream::available`]
    /// met, which the next read reports.
    connection_reset: AtomicBool,
    /// `toString()`.
    description: String,
}

/// `java.net.Socket`: a TCP connection.
#[derive(Clone)]
pub struct Socket(Arc<SocketInner>);

impl Socket {
    /// `new Socket(InetAddress.getLoopbackAddress(), port)`.
    ///
    /// # Errors
    ///
    /// `IllegalArgumentException` for a port out of range, and
    /// `ConnectException` when nothing listens on it.
    pub fn connect_loopback(port: i32) -> Result<Socket> {
        let port = u16::try_from(port)
            .map_err(|_| LuceneError::illegal_argument(format!("port out of range:{port}")))?;
        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).map_err(to_java)?;
        Ok(Socket::over(stream, "localhost")?)
    }

    /// The socket of the connected `stream`; `host_name` is the resolved
    /// part of `InetAddress.toString()`.
    fn over(stream: TcpStream, host_name: &str) -> io::Result<Socket> {
        let peer = stream.peer_addr().map_err(to_java)?;
        let local = stream.local_addr().map_err(to_java)?;
        Ok(Socket(Arc::new(SocketInner {
            stream: RwLock::new(Some(Arc::new(stream))),
            connection_reset: AtomicBool::new(false),
            description: format!(
                "Socket[addr={host_name}/{},port={},localport={}]",
                peer.ip(),
                peer.port(),
                local.port()
            ),
        })))
    }

    /// The open connection.
    fn stream(&self) -> io::Result<Arc<TcpStream>> {
        self.0
            .stream
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(socket_closed)
    }

    /// `isClosed()`.
    pub fn is_closed(&self) -> bool {
        self.0
            .stream
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
    }

    /// `setSoTimeout(timeout)`: the longest a read waits, in milliseconds; 0
    /// waits forever.
    ///
    /// # Errors
    ///
    /// `SocketException` when the socket is closed.
    pub fn set_so_timeout(&self, timeout: u32) -> io::Result<()> {
        let timeout = (timeout != 0).then(|| Duration::from_millis(u64::from(timeout)));
        self.stream()?.set_read_timeout(timeout).map_err(to_java)
    }

    /// `getInputStream()`.
    pub fn get_input_stream(&self) -> SocketInputStream {
        SocketInputStream(self.clone())
    }

    /// `getOutputStream()`.
    pub fn get_output_stream(&self) -> SocketOutputStream {
        SocketOutputStream(self.clone())
    }

    /// Shuts `how` down; a peer that already ended the connection is not an
    /// error, as `sun.nio.ch.Net.shutdown` ignores `ENOTCONN`.
    fn shutdown(stream: &TcpStream, how: Shutdown) -> io::Result<()> {
        match stream.shutdown(how) {
            Err(e) if e.kind() != io::ErrorKind::NotConnected => Err(to_java(e)),
            _ => Ok(()),
        }
    }

    /// `shutdownOutput()`: the peer reads the end of the stream.
    ///
    /// # Errors
    ///
    /// `SocketException` when the socket is closed.
    pub fn shutdown_output(&self) -> io::Result<()> {
        Socket::shutdown(&*self.stream()?, Shutdown::Write)
    }

    /// `close()`: ends the whole connection, whoever else holds the socket or
    /// its streams, and wakes a read in progress. A second close does
    /// nothing.
    ///
    /// # Errors
    ///
    /// The failure of the shutdown.
    pub fn close(&self) -> io::Result<()> {
        let stream = self
            .0
            .stream
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match stream {
            Some(stream) => Socket::shutdown(&stream, Shutdown::Both),
            None => Ok(()),
        }
    }
}

impl fmt::Display for Socket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.description)
    }
}

/// What `Socket.getInputStream()` returns.
#[derive(Clone)]
pub struct SocketInputStream(Socket);

impl SocketInputStream {
    /// `available()`: a value above 0 when a read would not block, 0
    /// otherwise and at the end of the stream.
    ///
    /// The stream is made non-blocking for the time of one peek, so a
    /// connection is read and written by one thread only, as Lucene's tests
    /// do.
    ///
    /// **Divergence from Lucene 10.6.1.** Java returns the number of bytes
    /// ready (`FIONREAD`); `std::net` does not expose it, so this returns 1.
    /// Every caller compares the value with 0 only.
    ///
    /// # Errors
    ///
    /// `SocketException` when the socket is closed.
    pub fn available(&self) -> io::Result<usize> {
        let stream = self.0.stream()?;
        stream.set_nonblocking(true).map_err(to_java)?;
        let peeked = loop {
            match stream.peek(&mut [0u8; 1]) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                peeked => break peeked,
            }
        };
        stream.set_nonblocking(false).map_err(to_java)?;
        match peeked {
            Ok(n) => Ok(n),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(0),
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {
                // `FIONREAD` does not report a reset, and the peek consumed
                // it: the next read throws it.
                self.0 .0.connection_reset.store(true, Ordering::SeqCst);
                Ok(0)
            }
            Err(e) => Err(to_java(e)),
        }
    }
}

impl Read for SocketInputStream {
    /// `read(b, 0, b.length)`: 0 at the end of the stream.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let stream = self.0.stream()?;
        if self.0 .0.connection_reset.load(Ordering::SeqCst) {
            return Err(exception(SOCKET_EXCEPTION, "Connection reset"));
        }
        let read = (&*stream).read(buf);
        match read {
            Ok(n) if n > 0 => Ok(n),
            // `NioSocketImpl.endRead`: a close ended the read.
            _ if self.0.is_closed() => Err(socket_closed()),
            read => read.map_err(to_java),
        }
    }
}

/// What `Socket.getOutputStream()` returns.
#[derive(Clone)]
pub struct SocketOutputStream(Socket);

impl Write for SocketOutputStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let stream = self.0.stream()?;
        let written = (&*stream).write(buf);
        match written {
            Ok(n) => Ok(n),
            Err(_) if self.0.is_closed() => Err(socket_closed()),
            Err(e) => Err(to_java(e)),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct InputBuffer {
    input: SocketInputStream,
    buf: Vec<u8>,
    pos: usize,
    count: usize,
}

/// `java.io.BufferedInputStream` over a socket's stream.
#[derive(Clone)]
pub struct BufferedInputStream(Arc<Mutex<InputBuffer>>);

impl BufferedInputStream {
    /// `new BufferedInputStream(in, size)`.
    pub fn new(input: SocketInputStream, size: usize) -> Self {
        BufferedInputStream(Arc::new(Mutex::new(InputBuffer {
            input,
            buf: vec![0; size],
            pos: 0,
            count: 0,
        })))
    }

    /// `available()`: the bytes buffered plus those of the socket (see
    /// [`SocketInputStream::available`]).
    ///
    /// # Errors
    ///
    /// `SocketException` when the socket is closed.
    pub fn available(&self) -> io::Result<usize> {
        let state = lock(&self.0);
        let n = state.count - state.pos;
        Ok(n + state.input.available()?)
    }
}

impl Read for BufferedInputStream {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let mut state = lock(&self.0);
        let state = &mut *state;
        if state.pos >= state.count {
            if out.len() >= state.buf.len() {
                return state.input.read(out);
            }
            state.pos = 0;
            state.count = 0;
            state.count = state.input.read(&mut state.buf)?;
        }
        let n = out.len().min(state.count - state.pos);
        out[..n].copy_from_slice(&state.buf[state.pos..state.pos + n]);
        state.pos += n;
        Ok(n)
    }
}

struct OutputBuffer {
    output: SocketOutputStream,
    buf: Vec<u8>,
    size: usize,
}

impl OutputBuffer {
    /// `flushBuffer()`.
    fn flush_buffer(&mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            self.output.write_all(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }
}

/// `java.io.BufferedOutputStream` over a socket's stream: what it holds when
/// it is dropped without a `flush()` is lost, as in Java.
#[derive(Clone)]
pub struct BufferedOutputStream(Arc<Mutex<OutputBuffer>>);

impl BufferedOutputStream {
    /// `new BufferedOutputStream(out)`.
    pub fn new(output: SocketOutputStream) -> Self {
        BufferedOutputStream::with_size(output, DEFAULT_BUFFER_SIZE)
    }

    /// `new BufferedOutputStream(out, size)`.
    pub fn with_size(output: SocketOutputStream, size: usize) -> Self {
        BufferedOutputStream(Arc::new(Mutex::new(OutputBuffer {
            output,
            buf: Vec::with_capacity(size),
            size,
        })))
    }
}

impl Write for BufferedOutputStream {
    /// `write(b, 0, b.length)`: takes the whole of `b`.
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let mut state = lock(&self.0);
        if b.len() >= state.size {
            // If the request length exceeds the max size of the output
            // buffer, flush the buffer and then write the data directly.
            state.flush_buffer()?;
            state.output.write_all(b)?;
            return Ok(b.len());
        }
        if b.len() > state.size - state.buf.len() {
            state.flush_buffer()?;
        }
        state.buf.extend_from_slice(b);
        Ok(b.len())
    }

    /// `flush()`.
    fn flush(&mut self) -> io::Result<()> {
        let mut state = lock(&self.0);
        state.flush_buffer()?;
        state.output.flush()
    }
}

struct ServerSocketInner {
    /// The listener; `None` once closed.
    listener: Mutex<Option<TcpListener>>,
    local_port: i32,
}

/// `java.net.ServerSocket`, bound to the loopback address.
#[derive(Clone)]
pub struct ServerSocket(Arc<ServerSocketInner>);

impl ServerSocket {
    /// `new ServerSocket(port, 0, InetAddress.getLoopbackAddress())`; port 0
    /// takes a free one.
    ///
    /// **Divergence from Lucene 10.6.1.** Java's backlog of 0 means its
    /// default, 50 pending connections; `std::net` sets its own and offers no
    /// way to choose it.
    ///
    /// # Errors
    ///
    /// The failure of the bind.
    pub fn bind_loopback(port: u16) -> io::Result<ServerSocket> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).map_err(to_java)?;
        listener.set_nonblocking(true).map_err(to_java)?;
        let local_port = i32::from(listener.local_addr().map_err(to_java)?.port());
        Ok(ServerSocket(Arc::new(ServerSocketInner {
            listener: Mutex::new(Some(listener)),
            local_port,
        })))
    }

    /// `getLocalPort()`.
    pub fn get_local_port(&self) -> i32 {
        self.0.local_port
    }

    /// `accept()`: waits for a connection.
    ///
    /// **Divergence from Lucene 10.6.1.** Java blocks in the system, and
    /// `close()` wakes it; a blocked [`TcpListener::accept`] cannot be woken,
    /// so this polls a non-blocking listener.
    ///
    /// # Errors
    ///
    /// `SocketException` once the socket is closed, by any thread.
    pub fn accept(&self) -> io::Result<Socket> {
        loop {
            let accepted = match &*lock(&self.0.listener) {
                Some(listener) => listener.accept(),
                None => return Err(socket_closed()),
            };
            match accepted {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).map_err(to_java)?;
                    return Socket::over(stream, "");
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(ACCEPT_POLL_INTERVAL);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(to_java(e)),
            }
        }
    }

    /// `close()`: refuses new connections and ends an `accept()` in progress.
    /// A second close does nothing.
    ///
    /// # Errors
    ///
    /// None; the signature is Java's.
    pub fn close(&self) -> io::Result<()> {
        *lock(&self.0.listener) = None;
        Ok(())
    }
}
