//! A rate-limiting [`IndexOutput`].
//!
//! Ported from `org.apache.lucene.store.RateLimitedIndexOutput`.

use std::sync::Arc;

use super::{
    copy_bytes_through, CopyBuffer, DataInput, DataOutput, FilterIndexOutput, IndexOutput,
    RateLimiter,
};
use crate::error::Result;

/// An [`IndexOutput`] that pauses periodically so that the write throughput
/// stays under the limit imposed by a [`RateLimiter`].
///
/// Equivalent to `org.apache.lucene.store.RateLimitedIndexOutput`, which Lucene
/// marks `@lucene.internal` and uses to throttle merge writes.
///
/// The output counts the bytes handed to it and calls [`RateLimiter::pause`]
/// once more than [`RateLimiter::get_min_pause_check_bytes`] have accumulated.
/// A single `write_bytes` call is never split, so the instantaneous write rate
/// can briefly exceed the limit after an idle period; Lucene accepts the same
/// trade-off (LUCENE-10448).
///
/// # Divergence from Lucene 10.6.1
///
/// Java extends `FilterIndexOutput`; Rust has no inheritance, so this type
/// contains one and delegates to it, overriding the same five write methods
/// Java overrides. The rate limiter is held behind an [`Arc`] because a single
/// limiter is shared by every output taking part in one merge, which Java
/// expresses with a shared object reference. `copy_bytes` is the
/// `DataOutput.copyBytes` Java inherits, implemented here only to hold its
/// per-instance `copyBuffer`, which a trait's default method cannot.
pub struct RateLimitedIndexOutput {
    inner: FilterIndexOutput,
    rate_limiter: Arc<dyn RateLimiter>,
    /// How many bytes have been written since `rate_limiter.pause` was last
    /// called.
    bytes_since_last_pause: i64,
    /// Cached so that the shared limiter's atomically-read minimum is not
    /// re-read on every write.
    current_min_pause_check_bytes: i64,
    /// `DataOutput.copyBuffer` (`DataOutput.java:278-279`).
    copy_buffer: CopyBuffer,
}

impl RateLimitedIndexOutput {
    /// Wraps `out`, throttling it with `rate_limiter`.
    ///
    /// Equivalent to `RateLimitedIndexOutput(RateLimiter, IndexOutput)`.
    pub fn new(rate_limiter: Arc<dyn RateLimiter>, out: Box<dyn IndexOutput>) -> Self {
        let resource_description =
            format!("RateLimitedIndexOutput({})", out.resource_description());
        let name = out.name().to_string();
        let current_min_pause_check_bytes = rate_limiter.get_min_pause_check_bytes();
        Self {
            inner: FilterIndexOutput::new(resource_description, name, out),
            rate_limiter,
            bytes_since_last_pause: 0,
            current_min_pause_check_bytes,
            copy_buffer: CopyBuffer::default(),
        }
    }

    /// Returns the wrapped output.
    ///
    /// Equivalent to `FilterIndexOutput.getDelegate()`.
    pub fn get_delegate(&self) -> &dyn IndexOutput {
        self.inner.get_delegate()
    }

    /// Returns the rate limiter throttling this output.
    pub fn rate_limiter(&self) -> &Arc<dyn RateLimiter> {
        &self.rate_limiter
    }

    /// Pauses if enough bytes have accumulated since the last pause.
    ///
    /// Equivalent to `RateLimitedIndexOutput.checkRate()`.
    fn check_rate(&mut self) -> Result<()> {
        if self.bytes_since_last_pause > self.current_min_pause_check_bytes {
            self.rate_limiter.pause(self.bytes_since_last_pause)?;
            self.bytes_since_last_pause = 0;
            self.current_min_pause_check_bytes = self.rate_limiter.get_min_pause_check_bytes();
        }
        Ok(())
    }

    /// Counts the `length` bytes of a variable-length integer at once when none
    /// of them can cause a pause, and says whether it did.
    ///
    /// Java writes such an integer with one `writeByte` per byte
    /// (`DataOutput.java:198-204`, `:244-250`), each of which compares the bytes
    /// since the last pause with the minimum. That count only grows until it
    /// exceeds the minimum, so while it stays within the minimum with the whole
    /// integer, no byte pauses, and one comparison decides for all of them.
    #[inline]
    fn count_without_pause(&mut self, length: i64) -> bool {
        let bytes = self.bytes_since_last_pause + length;
        if bytes > self.current_min_pause_check_bytes {
            return false;
        }
        self.bytes_since_last_pause = bytes;
        true
    }
}

/// How many bytes the variable-length form of `i`, read as unsigned, takes:
/// one for every 7 bits, and at least one.
#[inline]
fn variable_length(i: u64) -> i64 {
    i64::from((u64::BITS - (i | 1).leading_zeros()).div_ceil(7))
}

impl DataOutput for RateLimitedIndexOutput {
    /// `IndexOutput.toString()`: the resource description
    /// (`IndexOutput.java:73-75`).
    fn to_java_string(&self) -> String {
        self.resource_description().to_string()
    }

    fn write_byte(&mut self, b: u8) -> Result<()> {
        self.bytes_since_last_pause += 1;
        self.check_rate()?;
        self.inner.get_delegate_mut().write_byte(b)
    }

    fn write_bytes(&mut self, b: &[u8], offset: usize, length: usize) -> Result<()> {
        self.bytes_since_last_pause += length as i64;
        self.check_rate()?;
        // The byte slice is written without pauses. This can cause the instant
        // write rate to breach the limit if there have been no writes for long
        // enough to keep the average within it. See LUCENE-10448.
        self.inner.get_delegate_mut().write_bytes(b, offset, length)
    }

    fn write_short(&mut self, i: i16) -> Result<()> {
        self.bytes_since_last_pause += std::mem::size_of::<i16>() as i64;
        self.check_rate()?;
        self.inner.get_delegate_mut().write_short(i)
    }

    fn write_int(&mut self, i: i32) -> Result<()> {
        self.bytes_since_last_pause += std::mem::size_of::<i32>() as i64;
        self.check_rate()?;
        self.inner.get_delegate_mut().write_int(i)
    }

    fn write_long(&mut self, i: i64) -> Result<()> {
        self.bytes_since_last_pause += std::mem::size_of::<i64>() as i64;
        self.check_rate()?;
        self.inner.get_delegate_mut().write_long(i)
    }

    /// The inherited `DataOutput.writeVInt(int)` (`DataOutput.java:198-204`),
    /// with the pauses of its `writeByte` calls.
    ///
    /// PERF: one call on the delegate instead of one per byte, unless a byte
    /// can cause a pause; the bytes and the pauses are the same.
    fn write_v_int(&mut self, mut i: i32) -> Result<()> {
        if self.count_without_pause(variable_length(u64::from(i as u32))) {
            return self.inner.get_delegate_mut().write_v_int(i);
        }
        while (i & !0x7F) != 0 {
            self.write_byte((0x80 | (i & 0x7F)) as u8)?;
            i = ((i as u32) >> 7) as i32;
        }
        self.write_byte(i as u8)
    }

    /// The inherited private `DataOutput.writeSignedVLong(long)`
    /// (`DataOutput.java:244-250`), in which `writeVLong` and `writeZLong`
    /// end; see [`write_v_int`](Self::write_v_int).
    fn write_signed_v_long(&mut self, mut i: i64) -> Result<()> {
        if self.count_without_pause(variable_length(i as u64)) {
            return self.inner.get_delegate_mut().write_signed_v_long(i);
        }
        while (i & !0x7F_i64) != 0 {
            self.write_byte((0x80 | (i & 0x7F_i64)) as u8)?;
            i = (i as u64 >> 7) as i64;
        }
        self.write_byte(i as u8)
    }

    /// `DataOutput.copyBytes(DataInput, long)`, which
    /// `RateLimitedIndexOutput` inherits: its own `copyBuffer`, and every
    /// chunk through this output's rate-limited `writeBytes`
    /// (`DataOutput.java:281-293`).
    fn copy_bytes(&mut self, input: &mut dyn DataInput, num_bytes: i64) -> Result<()> {
        // PERF: one buffer per output, as Java's, not one per call.
        let mut buffer = self.copy_buffer.take();
        let result = copy_bytes_through(self, &mut buffer, input, num_bytes);
        self.copy_buffer.restore(buffer);
        result
    }
}

impl IndexOutput for RateLimitedIndexOutput {
    fn close(&mut self) -> Result<()> {
        self.inner.close()
    }

    fn file_pointer(&self) -> i64 {
        self.inner.file_pointer()
    }

    fn checksum(&self) -> Result<i64> {
        self.inner.checksum()
    }

    fn resource_description(&self) -> &str {
        self.inner.resource_description()
    }

    fn name(&self) -> &str {
        self.inner.name()
    }

    /// A `FilterIndexOutput` subclass (`RateLimitedIndexOutput.java:26`), over
    /// its `out`.
    fn as_filter_index_output(&self) -> Option<&dyn IndexOutput> {
        Some(self.inner.get_delegate())
    }
}

impl std::fmt::Debug for RateLimitedIndexOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RateLimitedIndexOutput")
            .field("name", &self.inner.name())
            .field("resource_description", &self.inner.resource_description())
            .field("bytes_since_last_pause", &self.bytes_since_last_pause)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::Mutex;

    use super::*;
    use crate::store::{ByteBuffersDirectory, Directory, DEFAULT_IO_CONTEXT};
    use crate::util::BitUtil;

    /// Records the argument of every `pause`, and answers a new minimum after
    /// each one, as a limiter whose rate changes does.
    struct RecordingRateLimiter {
        pauses: Mutex<Vec<i64>>,
        min_pause_check_bytes: AtomicI64,
    }

    impl RateLimiter for RecordingRateLimiter {
        fn set_mb_per_sec(&self, _mb_per_sec: f64) -> Result<()> {
            Ok(())
        }

        fn get_mb_per_sec(&self) -> f64 {
            1.0
        }

        fn pause(&self, bytes: i64) -> Result<i64> {
            self.pauses.lock().unwrap().push(bytes);
            let min = self.min_pause_check_bytes.load(Ordering::Relaxed);
            self.min_pause_check_bytes
                .store((min + 1) % 24, Ordering::Relaxed);
            Ok(0)
        }

        fn get_min_pause_check_bytes(&self) -> i64 {
            self.min_pause_check_bytes.load(Ordering::Relaxed)
        }
    }

    /// `DataOutput.writeVInt` and `writeSignedVLong` as Lucene writes them:
    /// every byte through `writeByte`.
    fn write_byte_by_byte(out: &mut dyn IndexOutput, mut bits: u64) {
        while bits > 0x7F {
            out.write_byte((0x80 | (bits & 0x7F)) as u8).unwrap();
            bits >>= 7;
        }
        out.write_byte(bits as u8).unwrap();
    }

    /// What one write of the test sequence is.
    #[derive(Clone, Copy)]
    enum Write {
        VInt(i32),
        ZInt(i32),
        VLong(i64),
        ZLong(i64),
        Byte(u8),
        Int(i32),
    }

    /// Writes `writes` through a rate-limited output whose first minimum is
    /// `min`, and answers the bytes, and the pauses with the file pointer the
    /// writes had reached; `by_byte` writes the integers byte by byte.
    fn run(writes: &[Write], min: i64, by_byte: bool) -> (Vec<u8>, Vec<(usize, Vec<i64>)>) {
        let limiter = Arc::new(RecordingRateLimiter {
            pauses: Mutex::new(Vec::new()),
            min_pause_check_bytes: AtomicI64::new(min),
        });
        let dir = ByteBuffersDirectory::new();
        let mut out = RateLimitedIndexOutput::new(
            Arc::clone(&limiter) as Arc<dyn RateLimiter>,
            dir.create_output("o", &*DEFAULT_IO_CONTEXT).unwrap(),
        );
        let mut pauses = Vec::new();
        for (index, write) in writes.iter().enumerate() {
            match *write {
                Write::Byte(b) => out.write_byte(b).unwrap(),
                Write::Int(i) => out.write_int(i).unwrap(),
                Write::VInt(i) if by_byte => write_byte_by_byte(&mut out, u64::from(i as u32)),
                Write::ZInt(i) if by_byte => {
                    let bits = BitUtil::zig_zag_encode(i) as u32;
                    write_byte_by_byte(&mut out, u64::from(bits));
                }
                Write::VLong(i) if by_byte => write_byte_by_byte(&mut out, i as u64),
                Write::ZLong(i) if by_byte => {
                    write_byte_by_byte(&mut out, BitUtil::zig_zag_encode_long(i) as u64);
                }
                Write::VInt(i) => out.write_v_int(i).unwrap(),
                Write::ZInt(i) => out.write_z_int(i).unwrap(),
                Write::VLong(i) => out.write_v_long(i).unwrap(),
                Write::ZLong(i) => out.write_z_long(i).unwrap(),
            }
            let new = std::mem::take(&mut *limiter.pauses.lock().unwrap());
            if !new.is_empty() {
                pauses.push((index, new));
            }
        }
        let length = out.file_pointer() as usize;
        out.close().unwrap();
        let mut input = dir.open_input("o", &*DEFAULT_IO_CONTEXT).unwrap();
        let mut bytes = vec![0u8; length];
        input.read_bytes(Some(&mut bytes), 0, length).unwrap();
        (bytes, pauses)
    }

    #[test]
    fn variable_length_is_the_number_of_bytes_written() {
        for shift in 0..64 {
            for value in [1u64 << shift, (1u64 << shift) - 1, u64::MAX >> shift] {
                let (bytes, _) = run(
                    &[Write::ZLong(BitUtil::zig_zag_decode_long(value as i64))],
                    0,
                    true,
                );
                assert_eq!(variable_length(value), bytes.len() as i64, "{value:#x}");
            }
        }
    }

    /// The integers written whole give the bytes and the pauses, at the same
    /// writes and with the same arguments, of the integers written byte by
    /// byte, for minimums below, at and above the length of each integer.
    #[test]
    fn integers_pause_as_their_bytes_do() {
        let mut writes = Vec::new();
        for shift in 0..32 {
            for i in [
                1i32 << shift,
                (1i32 << shift).wrapping_sub(1),
                i32::MIN >> shift,
            ] {
                writes.extend([Write::VInt(i), Write::ZInt(i), Write::Byte(i as u8)]);
            }
        }
        for shift in 0..63 {
            for i in [1i64 << shift, (1i64 << shift) - 1] {
                writes.extend([Write::VLong(i), Write::ZLong(i), Write::ZLong(-i)]);
                writes.push(Write::Int(shift));
            }
        }
        writes.push(Write::ZLong(i64::MIN));
        for min in 0..24 {
            let whole = run(&writes, min, false);
            let by_byte = run(&writes, min, true);
            assert!(!by_byte.1.is_empty());
            assert_eq!(whole, by_byte, "minimum {min}");
        }
        // A minimum that is never reached: no pause, the same bytes.
        let whole = run(&writes, i64::MAX, false);
        assert!(whole.1.is_empty());
        assert_eq!(whole, run(&writes, i64::MAX, true));
    }

    /// `writeVLong` refuses a negative value before it writes or counts
    /// anything (`DataOutput.java:236-241`).
    #[test]
    fn a_negative_v_long_is_refused() {
        let dir = ByteBuffersDirectory::new();
        let mut out = RateLimitedIndexOutput::new(
            Arc::new(crate::store::SimpleRateLimiter::new(1.0)),
            dir.create_output("o", &*DEFAULT_IO_CONTEXT).unwrap(),
        );
        assert!(out.write_v_long(-1).is_err());
        assert_eq!(out.bytes_since_last_pause, 0);
        assert_eq!(out.file_pointer(), 0);
    }
}
