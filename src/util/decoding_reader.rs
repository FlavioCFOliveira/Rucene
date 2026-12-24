//! The reader `IOUtils.getDecodingReader(InputStream, Charset)` returns.
//!
//! Lucene builds a JDK `BufferedReader` over an `InputStreamReader` whose
//! `CharsetDecoder` is set to `CodingErrorAction.REPORT`
//! (`IOUtils.java`, `getDecodingReader`). This module is that reader for the
//! charsets every Java platform must support, checked against JDK 25 for the
//! length each malformed sequence reports.

use std::io;

use crate::analysis::CharReader;
use crate::error::{LuceneError, LuceneErrorKind, Result};
use crate::store::java_nio_file::{io_exception, JavaIoException};

/// `sun.nio.cs.StreamDecoder`'s byte buffer size.
const BYTE_BUFFER_SIZE: usize = 8192;

/// `java.io.BufferedReader`'s buffer size.
const CHAR_BUFFER_SIZE: usize = 8192;

/// How one decoding step ended (`java.nio.charset.CoderResult`).
enum Step {
    /// The input is used up, or ends inside a sequence.
    Underflow,
    /// The output is full.
    Overflow,
    /// The next bytes, as many as given, are not a character.
    Malformed(usize),
}

/// The byte order of a UTF-16 decoder.
#[derive(Clone, Copy, Debug)]
enum ByteOrder {
    Big,
    Little,
}

/// The decoding state of a charset.
#[derive(Clone, Copy, Debug)]
enum Decoder {
    UsAscii,
    Iso8859_1,
    Utf8,
    /// The order is `None` until `UTF-16` has seen its first two bytes, which
    /// are a byte order mark or else make it big-endian.
    Utf16(Option<ByteOrder>),
}

impl Decoder {
    /// `Charset.forName(name)`: the charset with this name or alias, ignoring
    /// case.
    fn for_name(name: &str) -> Result<Self> {
        const CHARSETS: &[(Decoder, &[&str])] = &[
            (Decoder::Utf8, &["UTF-8", "UTF8", "unicode-1-1-utf-8"]),
            (
                Decoder::Iso8859_1,
                &[
                    "ISO-8859-1",
                    "819",
                    "8859_1",
                    "IBM-819",
                    "IBM819",
                    "ISO8859-1",
                    "ISO8859_1",
                    "ISO_8859-1",
                    "ISO_8859-1:1987",
                    "ISO_8859_1",
                    "cp819",
                    "csISOLatin1",
                    "iso-ir-100",
                    "l1",
                    "latin1",
                ],
            ),
            (
                Decoder::UsAscii,
                &[
                    "US-ASCII",
                    "646",
                    "ANSI_X3.4-1968",
                    "ANSI_X3.4-1986",
                    "ASCII",
                    "IBM367",
                    "ISO646-US",
                    "ISO_646.irv:1991",
                    "ascii7",
                    "cp367",
                    "csASCII",
                    "iso-ir-6",
                    "iso_646.irv:1983",
                    "us",
                ],
            ),
            (
                Decoder::Utf16(None),
                &["UTF-16", "UTF_16", "UnicodeBig", "unicode", "utf16"],
            ),
            (
                Decoder::Utf16(Some(ByteOrder::Big)),
                &[
                    "UTF-16BE",
                    "ISO-10646-UCS-2",
                    "UTF_16BE",
                    "UnicodeBigUnmarked",
                    "X-UTF-16BE",
                ],
            ),
            (
                Decoder::Utf16(Some(ByteOrder::Little)),
                &[
                    "UTF-16LE",
                    "UTF_16LE",
                    "UnicodeLittleUnmarked",
                    "X-UTF-16LE",
                ],
            ),
        ];
        let known = CHARSETS
            .iter()
            .find(|(_, names)| names.iter().any(|n| n.eq_ignore_ascii_case(name)));
        if let Some((decoder, _)) = known {
            return Ok(*decoder);
        }
        let legal = !name.is_empty()
            && name.chars().enumerate().all(|(i, c)| {
                c.is_ascii_alphanumeric() || (i != 0 && matches!(c, '-' | '+' | ':' | '_' | '.'))
            });
        let class = if legal {
            "java.nio.charset.UnsupportedCharsetException"
        } else {
            "java.nio.charset.IllegalCharsetNameException"
        };
        Err(LuceneError::unchecked(class, name))
    }

    /// Decodes `src[*sp..]` into `dst[*dp..]`, moving both positions past what
    /// was decoded.
    fn decode(&mut self, src: &[u8], sp: &mut usize, dst: &mut [u16], dp: &mut usize) -> Step {
        match self {
            Self::Utf8 => decode_utf8(src, sp, dst, dp),
            Self::UsAscii => decode_single_byte(src, sp, dst, dp, 0x7f),
            Self::Iso8859_1 => decode_single_byte(src, sp, dst, dp, 0xff),
            Self::Utf16(order) => decode_utf16(order, src, sp, dst, dp),
        }
    }
}

/// Decodes a charset whose bytes up to `max` are the code points of the same
/// value.
fn decode_single_byte(
    src: &[u8],
    sp: &mut usize,
    dst: &mut [u16],
    dp: &mut usize,
    max: u8,
) -> Step {
    for (&b, unit) in src[*sp..].iter().zip(&mut dst[*dp..]) {
        if b > max {
            return Step::Malformed(1);
        }
        *unit = u16::from(b);
        *sp += 1;
        *dp += 1;
    }
    match src.get(*sp) {
        None => Step::Underflow,
        Some(&b) if b > max => Step::Malformed(1),
        Some(_) => Step::Overflow,
    }
}

/// Decodes UTF-8.
fn decode_utf8(src: &[u8], sp: &mut usize, dst: &mut [u16], dp: &mut usize) -> Step {
    let (valid, malformed) = match std::str::from_utf8(&src[*sp..]) {
        Ok(text) => (text, None),
        Err(error) => {
            let valid = &src[*sp..*sp + error.valid_up_to()];
            (
                std::str::from_utf8(valid)
                    .expect("INVARIANT: the bytes up to valid_up_to() are UTF-8"),
                error.error_len(),
            )
        }
    };
    for c in valid.chars() {
        let mut units = [0u16; 2];
        let units = c.encode_utf16(&mut units);
        let Some(slot) = dst.get_mut(*dp..*dp + units.len()) else {
            return Step::Overflow;
        };
        slot.copy_from_slice(units);
        *dp += units.len();
        *sp += c.len_utf8();
    }
    match (malformed, &src[*sp..]) {
        (None, _) => Step::Underflow,
        // The JDK reads an encoded surrogate whole before it rejects it, where
        // Rust rejects its second byte.
        (Some(_), [0xed, 0xa0..=0xbf, rest @ ..]) => match rest {
            [] => Step::Underflow,
            [0x80..=0xbf, ..] => Step::Malformed(3),
            _ => Step::Malformed(2),
        },
        (Some(length), _) => Step::Malformed(length),
    }
}

/// Decodes UTF-16.
fn decode_utf16(
    order: &mut Option<ByteOrder>,
    src: &[u8],
    sp: &mut usize,
    dst: &mut [u16],
    dp: &mut usize,
) -> Step {
    loop {
        let [b1, b2, rest @ ..] = &src[*sp..] else {
            return Step::Underflow;
        };
        let current = match *order {
            Some(current) => current,
            None => {
                let (current, marked) = match (*b1, *b2) {
                    (0xfe, 0xff) => (ByteOrder::Big, true),
                    (0xff, 0xfe) => (ByteOrder::Little, true),
                    _ => (ByteOrder::Big, false),
                };
                *order = Some(current);
                if marked {
                    *sp += 2;
                    continue;
                }
                current
            }
        };
        let unit = |b1: u8, b2: u8| match current {
            ByteOrder::Big => u16::from_be_bytes([b1, b2]),
            ByteOrder::Little => u16::from_le_bytes([b1, b2]),
        };
        let first = unit(*b1, *b2);
        let mut units = [first, 0];
        let mut len = 1;
        match first {
            0xd800..=0xdbff => {
                let [b3, b4, ..] = rest else {
                    return Step::Underflow;
                };
                let second = unit(*b3, *b4);
                if !(0xdc00..=0xdfff).contains(&second) {
                    return Step::Malformed(4);
                }
                units[1] = second;
                len = 2;
            }
            0xdc00..=0xdfff => return Step::Malformed(2),
            _ => {}
        }
        let Some(slot) = dst.get_mut(*dp..*dp + len) else {
            return Step::Overflow;
        };
        slot.copy_from_slice(&units[..len]);
        *dp += len;
        *sp += 2 * len;
    }
}

/// `java.nio.charset.MalformedInputException(length)`.
fn malformed_input(length: usize) -> LuceneError {
    LuceneError::from(LuceneErrorKind::Io(
        JavaIoException::new(
            "java.nio.charset.MalformedInputException",
            Some(format!("Input length = {length}")),
        )
        .into_io_error(),
    ))
}

/// A reader of the characters a byte stream encodes, which reports malformed
/// input instead of replacing it.
///
/// Equivalent to the `Reader` of `IOUtils.getDecodingReader(InputStream,
/// Charset)`: a `BufferedReader` over an `InputStreamReader`. Both read ahead,
/// a block at a time, so a malformed sequence fails the read that decodes its
/// block, not the read that would return it, and the units decoded with it are
/// lost, as in Java.
pub struct DecodingReader<R> {
    /// The stream, until [`close`](CharReader::close).
    stream: Option<R>,
    decoder: Decoder,
    /// `StreamDecoder`'s buffer: `bytes[start..end]` were read and not decoded
    /// yet.
    bytes: Box<[u8]>,
    start: usize,
    end: usize,
    /// A failure of the stream met while looking whether it is ready: the next
    /// read's.
    failure: Option<io::Error>,
    /// `BufferedReader`'s buffer: `units[next..count]` were decoded and not
    /// returned yet.
    units: Box<[u16]>,
    next: usize,
    count: usize,
}

impl<R> std::fmt::Debug for DecodingReader<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecodingReader")
            .field("decoder", &self.decoder)
            .field("closed", &self.stream.is_none())
            .finish_non_exhaustive()
    }
}

impl<R: io::Read> DecodingReader<R> {
    /// A reader of `stream`, whose bytes are `charset`'s.
    ///
    /// # Errors
    ///
    /// Java's `IllegalCharsetNameException` or `UnsupportedCharsetException`
    /// for a name that is not one of the supported charsets'.
    pub(crate) fn new(stream: R, charset: &str) -> Result<Self> {
        Ok(Self {
            stream: Some(stream),
            decoder: Decoder::for_name(charset)?,
            bytes: vec![0; BYTE_BUFFER_SIZE].into_boxed_slice(),
            start: 0,
            end: 0,
            failure: None,
            units: vec![0; CHAR_BUFFER_SIZE].into_boxed_slice(),
            next: 0,
            count: 0,
        })
    }

    /// Reads UTF-16 code units into `buf`, which is not empty, and returns how
    /// many; `0` is the end of the stream.
    ///
    /// Equivalent to `Reader.read(char[], int, int)`.
    ///
    /// # Errors
    ///
    /// The stream's error, `MalformedInputException` ("Input length = n"), or
    /// `IOException("Stream closed")` on a closed reader.
    pub fn read_units(&mut self, buf: &mut [u16]) -> Result<usize> {
        if self.stream.is_none() {
            return Err(LuceneError::from(LuceneErrorKind::Io(io_exception(
                "Stream closed",
            ))));
        }
        let mut read = 0;
        while read < buf.len() {
            let step = self.read_buffered(&mut buf[read..])?;
            read += step;
            if step == 0 || !self.ready() {
                break;
            }
        }
        Ok(read)
    }

    /// `BufferedReader.read1(char[], int, int)`: units of the buffer, filled
    /// again when it is used up, or straight from the decoder when `buf` is no
    /// shorter than the buffer. `0` is the end of the stream.
    fn read_buffered(&mut self, buf: &mut [u16]) -> Result<usize> {
        if self.next >= self.count {
            if buf.len() >= CHAR_BUFFER_SIZE {
                return self.decode_block(buf);
            }
            let mut units = std::mem::take(&mut self.units);
            let filled = self.decode_block(&mut units);
            self.units = units;
            self.next = 0;
            self.count = 0;
            self.count = filled?;
        }
        let read = buf.len().min(self.count - self.next);
        buf[..read].copy_from_slice(&self.units[self.next..self.next + read]);
        self.next += read;
        Ok(read)
    }

    /// `StreamDecoder.implRead(char[], int, int)`: decodes what the stream has
    /// ready into `buf`, which holds a block. `0` is the end of the stream.
    fn decode_block(&mut self, buf: &mut [u16]) -> Result<usize> {
        let mut written = 0;
        loop {
            let bytes = &self.bytes[..self.end];
            match self
                .decoder
                .decode(bytes, &mut self.start, buf, &mut written)
            {
                Step::Malformed(length) => return Err(malformed_input(length)),
                Step::Overflow => return Ok(written),
                Step::Underflow if written == buf.len() => return Ok(written),
                Step::Underflow if written > 0 => {
                    if !self.stream_ready() {
                        return Ok(written);
                    }
                }
                Step::Underflow => match self.fill() {
                    Ok(0) if self.start == self.end => return Ok(0),
                    // The stream ends inside a sequence.
                    Ok(0) => return Err(malformed_input(self.end - self.start)),
                    Ok(_) => {}
                    Err(error) => return Err(LuceneError::from(LuceneErrorKind::Io(error))),
                },
            }
        }
    }

    /// `StreamDecoder.implReady()`: bytes are left to decode, or the stream has
    /// more.
    fn ready(&mut self) -> bool {
        self.start < self.end || self.stream_ready()
    }

    /// `StreamDecoder.inReady()`, which is `in.available() > 0`.
    ///
    /// A `Read` cannot say what it has available, so this reads it: the bytes
    /// join the ones to decode, where Java's next read puts them.
    fn stream_ready(&mut self) -> bool {
        if self.failure.is_some() {
            return false;
        }
        match self.fill() {
            Ok(read) => read > 0,
            Err(error) => {
                self.failure = Some(error);
                false
            }
        }
    }

    /// Reads more bytes after the ones not decoded yet; `0` is the end of the
    /// stream.
    fn fill(&mut self) -> io::Result<usize> {
        if let Some(error) = self.failure.take() {
            return Err(error);
        }
        let Some(stream) = &mut self.stream else {
            return Ok(0);
        };
        self.bytes.copy_within(self.start..self.end, 0);
        self.end -= self.start;
        self.start = 0;
        loop {
            match stream.read(&mut self.bytes[self.end..]) {
                Ok(read) => {
                    self.end += read;
                    return Ok(read);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }

    /// Reads the rest of the text, as UTF-16 code units.
    ///
    /// # Errors
    ///
    /// Those of [`read_units`](Self::read_units).
    pub fn read_to_end(&mut self) -> Result<Vec<u16>> {
        let mut units = Vec::new();
        let mut len = 0;
        loop {
            units.resize(len + BYTE_BUFFER_SIZE, 0);
            let read = self.read_units(&mut units[len..])?;
            len += read;
            if read == 0 {
                units.truncate(len);
                return Ok(units);
            }
        }
    }

    /// Reads the rest of the text.
    ///
    /// # Errors
    ///
    /// Those of [`read_units`](Self::read_units).
    pub fn read_to_string(mut self) -> Result<String> {
        // No supported decoder produces a lone surrogate, so nothing is lost.
        Ok(crate::analysis::character_utils::utf16_to_string(
            &self.read_to_end()?,
        ))
    }
}

impl<R: io::Read + Send + Sync> CharReader for DecodingReader<R> {
    fn read(&mut self, buf: &mut [u16]) -> Result<usize> {
        self.read_units(buf)
    }

    fn close(&mut self) -> Result<()> {
        self.stream = None;
        Ok(())
    }
}
