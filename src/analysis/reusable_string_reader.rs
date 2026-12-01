//! A reusable character reader backed by a string, ported from
//! `org.apache.lucene.analysis.ReusableStringReader`.

#![deny(unsafe_code)]

use crate::analysis::CharReader;
use crate::error::Result;

/// Internal reader that can be reset with a new string.
///
/// Equivalent to `org.apache.lucene.analysis.ReusableStringReader`.
#[derive(Debug, Default)]
pub struct ReusableStringReader {
    chars: Vec<u16>,
    pos: usize,
    size: usize,
}

impl ReusableStringReader {
    /// Creates an empty reader.
    pub fn new() -> Self {
        Self::default()
    }

    /// Resets the reader to read from `value`.
    ///
    /// Equivalent to `ReusableStringReader.setValue(String)`, which keeps a
    /// reference to the string (`ReusableStringReader.java:29-33`): the text
    /// is encoded straight into the reader's buffer, which is reused, with no
    /// intermediate copy of the string.
    pub fn set_value(&mut self, value: impl AsRef<str>) {
        let value = value.as_ref();
        self.chars.clear();
        // PERF: an ASCII string is one unit per byte, written by a
        // length-known extend; `utf8_to_utf16` otherwise.
        if value.is_ascii() {
            self.chars.extend(value.bytes().map(u16::from));
        } else {
            utf8_to_utf16(value, &mut self.chars);
        }
        self.size = self.chars.len();
        self.pos = 0;
    }
}

/// The mask of the high bit of each byte of a little-endian `u64` word.
const NON_ASCII_MASK: u64 = 0x8080_8080_8080_8080;

/// Replaces the contents of `out` with the UTF-16 code units of `value`: the
/// units `str::encode_utf16` yields, in the same order.
///
/// **Internal deviation from Lucene 10.5.0, no observable difference.** Java's
/// `ReusableStringReader` reads a `String`, which is already UTF-16; the port
/// holds Rust's UTF-8 `str` and must transcode it, which Lucene never does.
///
/// PERF (rmp #691, F22-1-3): `Vec::extend(str::encode_utf16())` pays a
/// capacity check and a push per unit (`EncodeUtf16` is not `TrustedLen`).
/// Here the buffer is sized once to the byte length (a UTF-8 string never has
/// more UTF-16 units than bytes), ASCII runs are found eight bytes at a time
/// and widened by a plain copy loop, and every other scalar is decoded from
/// its UTF-8 lead byte; the buffer is then cut to the units written.
fn utf8_to_utf16(value: &str, out: &mut Vec<u16>) {
    let bytes = value.as_bytes();
    out.clear();
    out.resize(bytes.len(), 0);
    let units = out.as_mut_slice();
    let mut i = 0;
    let mut o = 0;
    while i < bytes.len() {
        let run = ascii_prefix_len(&bytes[i..]);
        if run > 0 {
            for (unit, &byte) in units[o..o + run].iter_mut().zip(&bytes[i..i + run]) {
                *unit = u16::from(byte);
            }
            i += run;
            o += run;
            if i == bytes.len() {
                break;
            }
        }
        // `value` is valid UTF-8, so the lead byte announces exactly the
        // continuation bytes that follow it.
        let lead = u32::from(bytes[i]);
        if lead < 0xE0 {
            // Two bytes: U+0080..U+07FF.
            units[o] = (((lead & 0x1F) << 6) | (u32::from(bytes[i + 1]) & 0x3F)) as u16;
            i += 2;
            o += 1;
        } else if lead < 0xF0 {
            // Three bytes: U+0800..U+FFFF, one unit.
            units[o] = (((lead & 0x0F) << 12)
                | ((u32::from(bytes[i + 1]) & 0x3F) << 6)
                | (u32::from(bytes[i + 2]) & 0x3F)) as u16;
            i += 3;
            o += 1;
        } else {
            // Four bytes: U+10000..U+10FFFF, a surrogate pair.
            let scalar = (((lead & 0x07) << 18)
                | ((u32::from(bytes[i + 1]) & 0x3F) << 12)
                | ((u32::from(bytes[i + 2]) & 0x3F) << 6)
                | (u32::from(bytes[i + 3]) & 0x3F))
                - 0x1_0000;
            units[o] = (0xD800 | (scalar >> 10)) as u16;
            units[o + 1] = (0xDC00 | (scalar & 0x3FF)) as u16;
            i += 4;
            o += 2;
        }
    }
    out.truncate(o);
}

/// The number of leading ASCII bytes of `bytes`, tested eight at a time.
#[inline]
fn ascii_prefix_len(bytes: &[u8]) -> usize {
    let (words, rest) = bytes.as_chunks::<8>();
    let mut len = 0;
    for word in words {
        let high = u64::from_le_bytes(*word) & NON_ASCII_MASK;
        if high != 0 {
            return len + (high.trailing_zeros() / 8) as usize;
        }
        len += 8;
    }
    len + rest
        .iter()
        .position(|byte| !byte.is_ascii())
        .unwrap_or(rest.len())
}

impl CharReader for ReusableStringReader {
    fn read(&mut self, buf: &mut [u16]) -> Result<usize> {
        if self.pos >= self.size {
            self.chars.clear();
            return Ok(0);
        }
        let n = (self.size - self.pos).min(buf.len());
        buf[..n].copy_from_slice(&self.chars[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }

    fn close(&mut self) -> Result<()> {
        self.pos = self.size;
        self.chars.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ASCII and non-ASCII values (accents, a supplementary character)
    /// read back as their UTF-16 units, whichever path encodes them.
    #[test]
    fn set_value_reads_the_utf16_units() {
        let mut reader = ReusableStringReader::new();
        for value in ["plain ascii", "a\u{e7}\u{e3}o \u{1F600} z", ""] {
            reader.set_value(value);
            let mut out = Vec::new();
            let mut buf = [0u16; 3];
            loop {
                let n = reader.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
            assert_eq!(out, value.encode_utf16().collect::<Vec<u16>>());
        }
    }

    /// `utf8_to_utf16` yields exactly the units of `str::encode_utf16` for
    /// ASCII, 2-, 3- and 4-byte scalars (surrogate pairs), the boundary
    /// scalars of each width, and mixed strings whose ASCII runs straddle the
    /// eight-byte words in every alignment; a reused buffer holding longer
    /// contents is fully replaced.
    #[test]
    fn utf8_to_utf16_matches_encode_utf16() {
        let mut cases: Vec<String> = [
            "",
            "plain ascii, longer than one eight-byte word",
            "\u{7f}\u{80}\u{7ff}\u{800}\u{ffff}\u{10000}\u{10ffff}",
            "\u{e9}\u{e7}\u{f1}\u{df}\u{3a9}\u{416}",
            "\u{4e2d}\u{6587}\u{d55c}\u{20ac}\u{fffd}\u{e000}",
            "\u{1F600}\u{1D11E}\u{20000}\u{1F1F5}\u{1F1F9}",
            "Lisboa \u{e9} a capital de Portugal \u{1F1F5}\u{1F1F9}; \u{4e2d}\u{6587} ok",
            "\u{1F600}abcdefgh\u{e9}abcdefghijklmnop\u{4e2d}a\u{10ffff}",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        for shift in 0..16 {
            let pad = "x".repeat(shift);
            cases.push(format!("{pad}\u{e9}{pad}\u{1F600}{pad}\u{800}{pad}"));
        }
        let mut out = vec![0xABCD_u16; 256];
        for value in &cases {
            utf8_to_utf16(value, &mut out);
            assert_eq!(out, value.encode_utf16().collect::<Vec<u16>>(), "{value:?}");
        }
        let all: String = (0..=0x10FFFF_u32).filter_map(char::from_u32).collect();
        utf8_to_utf16(&all, &mut out);
        assert!(out.iter().copied().eq(all.encode_utf16()));
    }

    #[test]
    fn reset_and_read() {
        let mut reader = ReusableStringReader::new();
        reader.set_value("hello world");

        let mut buf = [0u16; 5];
        assert_eq!(reader.read(&mut buf).unwrap(), 5);
        assert_eq!(String::from_utf16_lossy(&buf), "hello");

        reader.set_value("foo");
        assert_eq!(reader.read(&mut buf).unwrap(), 3);
        assert_eq!(String::from_utf16_lossy(&buf[..3]), "foo");
    }

    #[test]
    fn read_returns_zero_at_end() {
        let mut reader = ReusableStringReader::new();
        reader.set_value("hi");
        let mut buf = [0u16; 10];
        assert_eq!(reader.read(&mut buf).unwrap(), 2);
        assert_eq!(reader.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn close_exhausts_reader() {
        let mut reader = ReusableStringReader::new();
        reader.set_value("test");
        reader.close().unwrap();
        let mut buf = [0u16; 10];
        assert_eq!(reader.read(&mut buf).unwrap(), 0);
    }
}
