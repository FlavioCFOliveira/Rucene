//! Port of `com.carrotsearch.randomizedtesting.WriterOutputStream`
//! (randomizedtesting 2.9.2, `WriterOutputStream.java`).

use std::io::{self, Write};

/// A character sink: `java.io.Writer`, writing UTF-16 code units.
pub trait CharWriter {
    /// `write(cbuf, 0, len)`.
    fn write_chars(&mut self, cbuf: &[u16]) -> io::Result<()>;
    /// `flush()`.
    fn flush_chars(&mut self) -> io::Result<()>;
    /// `close()`.
    fn close_chars(&mut self) -> io::Result<()>;
}

/// `java.io.StringWriter`: the code units written.
#[derive(Debug, Default, Clone)]
pub struct StringWriter {
    units: Vec<u16>,
    /// The size of each `write` call received, in order.
    pub writes: Vec<usize>,
}

impl StringWriter {
    /// `new StringWriter()`.
    pub fn new() -> StringWriter {
        StringWriter::default()
    }

    /// `toString()`.
    pub fn text(&self) -> String {
        String::from_utf16_lossy(&self.units)
    }
}

impl CharWriter for StringWriter {
    fn write_chars(&mut self, cbuf: &[u16]) -> io::Result<()> {
        self.units.extend_from_slice(cbuf);
        self.writes.push(cbuf.len());
        Ok(())
    }
    fn flush_chars(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn close_chars(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The charsets the stream decodes: those of
/// `java.nio.charset.StandardCharsets` in JDK 25.
///
/// Each decoder replaces malformed input with `?`, as the Java constructors
/// configure it, one `?` for each sequence JDK 25's decoder reports. That is
/// Rust's `str::from_utf8` boundaries for UTF-8, except that an encoded
/// surrogate `ED A0..BF xx` is one sequence.
///
/// Java's constructor takes any `Charset`, an abstract class the JDK and its
/// providers extend with their conversion tables
/// (`WriterOutputStream.java:121`); the tables of the legacy charsets are not
/// provided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Charset {
    /// `UTF-8` (also `Charset.defaultCharset()` on JDK 18+).
    Utf8,
    /// `ISO-8859-1`.
    Iso8859_1,
    /// `US-ASCII`.
    UsAscii,
    /// `UTF-16`: big-endian unless a byte order mark, which is dropped, says
    /// otherwise.
    Utf16,
    /// `UTF-16BE`.
    Utf16Be,
    /// `UTF-16LE`.
    Utf16Le,
    /// `UTF-32`: big-endian unless a byte order mark says otherwise.
    Utf32,
    /// `UTF-32BE`.
    Utf32Be,
    /// `UTF-32LE`.
    Utf32Le,
}

/// An `OutputStream` that decodes bytes into characters for a `Writer`
/// (`WriterOutputStream`): bytes collect in a 128-byte input buffer, decode
/// into a character buffer of `buffer_size` units, and reach the writer
/// when that buffer fills, on `flush`, on `close`, or after every write
/// when `write_immediately`.
pub struct WriterOutputStream<W: CharWriter> {
    writer: W,
    charset: Charset,
    write_immediately: bool,
    /// The byte order of a UTF-16 or UTF-32 decoder, big-endian when true,
    /// once its first character is read.
    big_endian: Option<bool>,
    decoder_in: Vec<u8>,
    decoder_out: Vec<u16>,
    buffer_size: usize,
}

/// `DEFAULT_BUFFER_SIZE`.
const DEFAULT_BUFFER_SIZE: usize = 1024;
/// The input buffer's capacity (`ByteBuffer.allocate(128)`).
const IN_CAPACITY: usize = 128;

impl<W: CharWriter> WriterOutputStream<W> {
    /// `new WriterOutputStream(writer)`: UTF-8, 1024 units, not immediate.
    pub fn new(writer: W) -> WriterOutputStream<W> {
        WriterOutputStream::with_options(writer, Charset::Utf8, DEFAULT_BUFFER_SIZE, false)
    }

    /// `new WriterOutputStream(writer, charset, bufferSize, writeImmediately)`.
    ///
    /// As Java's `CharBuffer.allocate(bufferSize)`, a buffer smaller than a
    /// decoded character (0 units, or 1 unit for a supplementary character)
    /// never accepts it: the decoder reports an overflow, the empty buffer
    /// flushes nothing, and the write loops forever
    /// (`WriterOutputStream.java:259-270`).
    pub fn with_options(
        writer: W,
        charset: Charset,
        buffer_size: usize,
        write_immediately: bool,
    ) -> WriterOutputStream<W> {
        WriterOutputStream {
            writer,
            charset,
            write_immediately,
            big_endian: match charset {
                Charset::Utf16Be => Some(true),
                Charset::Utf16Le => Some(false),
                _ => None,
            },
            decoder_in: Vec::with_capacity(IN_CAPACITY),
            decoder_out: Vec::with_capacity(buffer_size),
            buffer_size,
        }
    }

    /// The writer.
    pub fn writer(&self) -> &W {
        &self.writer
    }

    /// `close()`: decodes the rest (a truncated sequence as `?`), flushes
    /// the characters and closes the writer.
    pub fn close(&mut self) -> io::Result<()> {
        self.process_input(true)?;
        self.flush_output()?;
        self.writer.close_chars()
    }

    /// Appends one decoded unit, flushing on overflow as `processInput`
    /// does until the unit fits.
    fn push_char(&mut self, u: u16) -> io::Result<()> {
        while self.decoder_out.len() >= self.buffer_size {
            self.flush_output()?;
        }
        self.decoder_out.push(u);
        Ok(())
    }

    fn push_scalar(&mut self, c: char) -> io::Result<()> {
        let mut buf = [0u16; 2];
        let units = c.encode_utf16(&mut buf);
        // A surrogate pair is decoded only when both units fit.
        while units.len() == 2 && self.buffer_size.saturating_sub(self.decoder_out.len()) < 2 {
            self.flush_output()?;
        }
        for &u in units.iter() {
            self.push_char(u)?;
        }
        Ok(())
    }

    /// Decodes one UTF-16 character of `input`, and answers how many bytes it
    /// took: 0 when it needs more.
    fn decode_utf16(&mut self, input: &[u8]) -> io::Result<usize> {
        let unit = |big_endian: bool, at: usize| {
            input.get(at..at + 2).map(|bytes| {
                let bytes = [bytes[0], bytes[1]];
                if big_endian {
                    u16::from_be_bytes(bytes)
                } else {
                    u16::from_le_bytes(bytes)
                }
            })
        };
        let Some(first) = unit(true, 0) else {
            return Ok(0);
        };
        let big_endian = match self.big_endian {
            Some(big_endian) => big_endian,
            None => {
                self.big_endian = Some(first != 0xFFFE);
                if matches!(first, 0xFEFF | 0xFFFE) {
                    return Ok(2);
                }
                true
            }
        };
        let first = unit(big_endian, 0).unwrap_or(first);
        match first {
            0xD800..=0xDBFF => {
                let Some(second) = unit(big_endian, 2) else {
                    return Ok(0);
                };
                match char::decode_utf16([first, second]).next() {
                    Some(Ok(c)) => self.push_scalar(c)?,
                    // The character after an unpaired surrogate goes with it.
                    _ => self.push_char(u16::from(b'?'))?,
                }
                return Ok(4);
            }
            0xDC00..=0xDFFF => self.push_char(u16::from(b'?'))?,
            _ => self.push_char(first)?,
        }
        Ok(2)
    }

    /// Decodes one UTF-32 character of `input`, and answers how many bytes it
    /// took: 0 when it needs more. A surrogate code point is a character, as
    /// for the JDK.
    fn decode_utf32(&mut self, input: &[u8]) -> io::Result<usize> {
        let Some(&bytes) = input.first_chunk::<4>() else {
            return Ok(0);
        };
        let big_endian = match self.big_endian {
            Some(big_endian) => big_endian,
            None => {
                // The marks each decoder drops at the start.
                let (big, little) = (
                    u32::from_be_bytes(bytes) == 0xFEFF,
                    u32::from_le_bytes(bytes) == 0xFEFF,
                );
                let (big_endian, marked) = match self.charset {
                    Charset::Utf32Be => (true, big),
                    Charset::Utf32Le => (false, little),
                    _ => (!little, big || little),
                };
                self.big_endian = Some(big_endian);
                if marked {
                    return Ok(4);
                }
                big_endian
            }
        };
        let c = if big_endian {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        };
        match (u16::try_from(c), char::from_u32(c)) {
            (Ok(unit), _) => self.push_char(unit)?,
            (_, Some(c)) => self.push_scalar(c)?,
            _ => self.push_char(u16::from(b'?'))?,
        }
        Ok(4)
    }

    /// `processInput(endOfInput)`: decodes what the input buffer holds.
    fn process_input(&mut self, end_of_input: bool) -> io::Result<()> {
        let input = std::mem::take(&mut self.decoder_in);
        let mut i = 0;
        while i < input.len() {
            match self.charset {
                Charset::Iso8859_1 => {
                    self.push_char(u16::from(input[i]))?;
                    i += 1;
                }
                Charset::UsAscii => {
                    let b = input[i];
                    self.push_char(if b < 0x80 {
                        u16::from(b)
                    } else {
                        u16::from(b'?')
                    })?;
                    i += 1;
                }
                Charset::Utf16
                | Charset::Utf16Be
                | Charset::Utf16Le
                | Charset::Utf32
                | Charset::Utf32Be
                | Charset::Utf32Le => {
                    let taken = if matches!(
                        self.charset,
                        Charset::Utf16 | Charset::Utf16Be | Charset::Utf16Le
                    ) {
                        self.decode_utf16(&input[i..])?
                    } else {
                        self.decode_utf32(&input[i..])?
                    };
                    if taken == 0 {
                        // A truncated character: wait for more input, or
                        // replace it at the end of the input.
                        if end_of_input {
                            self.push_char(u16::from(b'?'))?;
                        } else {
                            self.decoder_in.extend_from_slice(&input[i..]);
                        }
                        return Ok(());
                    }
                    i += taken;
                }
                Charset::Utf8 => match std::str::from_utf8(&input[i..]) {
                    Ok(s) => {
                        for c in s.chars() {
                            self.push_scalar(c)?;
                        }
                        i = input.len();
                    }
                    Err(e) => {
                        let valid = e.valid_up_to();
                        let s = std::str::from_utf8(&input[i..i + valid]).expect("valid prefix");
                        for c in s.chars() {
                            self.push_scalar(c)?;
                        }
                        i += valid;
                        // JDK's decoder reads ED A0..BF xx as a three-byte
                        // form whose value is a surrogate: one malformed
                        // sequence of the bytes read, where Rust reports
                        // each byte (observed against JDK 25).
                        if input[i] == 0xED
                            && input.get(i + 1).is_some_and(|b| (0xA0..=0xBF).contains(b))
                        {
                            match input.get(i + 2) {
                                Some(b) => {
                                    self.push_char(u16::from(b'?'))?;
                                    i += if (0x80..=0xBF).contains(b) { 3 } else { 2 };
                                }
                                None if end_of_input => {
                                    self.push_char(u16::from(b'?'))?;
                                    i = input.len();
                                }
                                None => {
                                    self.decoder_in.extend_from_slice(&input[i..]);
                                    return Ok(());
                                }
                            }
                            continue;
                        }
                        match e.error_len() {
                            Some(n) => {
                                self.push_char(u16::from(b'?'))?;
                                i += n;
                            }
                            None => {
                                // A truncated sequence: wait for more input,
                                // or replace it at the end of the input.
                                if end_of_input {
                                    self.push_char(u16::from(b'?'))?;
                                    i = input.len();
                                } else {
                                    self.decoder_in.extend_from_slice(&input[i..]);
                                    return Ok(());
                                }
                            }
                        }
                    }
                },
            }
        }
        Ok(())
    }

    /// `flushOutput()`.
    fn flush_output(&mut self) -> io::Result<()> {
        if !self.decoder_out.is_empty() {
            let out = std::mem::take(&mut self.decoder_out);
            self.writer.write_chars(&out)?;
        }
        Ok(())
    }
}

impl<W: CharWriter> Write for WriterOutputStream<W> {
    /// `write(b, off, len)`: fills the input buffer and decodes it, 128
    /// bytes at a time.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut off = 0;
        while off < buf.len() {
            let c = (buf.len() - off).min(IN_CAPACITY - self.decoder_in.len());
            self.decoder_in.extend_from_slice(&buf[off..off + c]);
            self.process_input(false)?;
            off += c;
        }
        if self.write_immediately {
            self.flush_output()?;
        }
        Ok(buf.len())
    }

    /// `flush()`: the decoded characters to the writer, then the writer.
    fn flush(&mut self) -> io::Result<()> {
        self.flush_output()?;
        self.writer.flush_chars()
    }
}
