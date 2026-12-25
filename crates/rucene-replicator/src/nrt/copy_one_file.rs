//! Port of `org.apache.lucene.replicator.nrt.CopyOneFile`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use rucene::codecs::codec_util;
use rucene::error::{LuceneError, Result};
use rucene::store::{DataInput, IndexOutput, DEFAULT_IO_CONTEXT};
use rucene::util::java_fmt::format_fixed;
use rucene::util::nano_time;

use super::copy_job::replica;
use super::file_meta_data::FileMetaData;
use super::node::bytes_to_string;
use super::replica_node::ReplicaNode;

/// A `DataInput` a job and its file copies read from, one after the other:
/// the connection to the primary.
pub type SharedDataInput = Arc<Mutex<dyn DataInput + Send>>;

/// Copies one file from an incoming DataInput to a dest filename in a local
/// Directory.
///
/// Equivalent to `CopyOneFile` (`CopyOneFile.java:30`). Its input, output and
/// buffer are references to objects others hold too — the job's connection
/// and buffer, and the output a transferred copy continues — so each is
/// behind a lock, taken for one call. The caller's lock on the job keeps two
/// threads from copying at once, as in Java.
pub struct CopyOneFile {
    input: SharedDataInput,
    out: Arc<Mutex<Box<dyn IndexOutput>>>,
    /// Weak: the replica holds the job, and the job this copy.
    dest: Weak<dyn ReplicaNode>,
    /// `CopyOneFile.name` (`CopyOneFile.java:34`).
    pub name: String,
    /// `CopyOneFile.tmpName` (`CopyOneFile.java:35`).
    pub tmp_name: String,
    /// `CopyOneFile.metaData` (`CopyOneFile.java:36`).
    pub meta_data: Arc<FileMetaData>,
    /// `CopyOneFile.bytesToCopy` (`CopyOneFile.java:37`).
    pub bytes_to_copy: i64,
    copy_start_ns: i64,
    buffer: Arc<Mutex<Vec<u8>>>,
    bytes_copied: AtomicI64,
}

/// Uses an object another thread may use too.
fn lock<T: ?Sized>(object: &Mutex<T>) -> MutexGuard<'_, T> {
    object.lock().unwrap_or_else(PoisonError::into_inner)
}

impl CopyOneFile {
    /// Starts the copy of the file `name` to a new temporary file of `dest`.
    ///
    /// Equivalent to `CopyOneFile(DataInput, ReplicaNode, String,
    /// FileMetaData, byte[])` (`CopyOneFile.java:43`).
    ///
    /// # Errors
    ///
    /// Java's `NullPointerException` when `meta_data` is `null`, once the
    /// temporary file is created; propagates what creating it raises, and the
    /// `IllegalStateException` of [`ReplicaNode::start_copy_file`].
    pub fn new(
        input: SharedDataInput,
        dest: &Arc<dyn ReplicaNode>,
        name: &str,
        meta_data: Option<Arc<FileMetaData>>,
        buffer: Arc<Mutex<Vec<u8>>>,
    ) -> Result<Self> {
        // TODO: pass correct IOCtx, e.g. seg total size
        let out = dest.create_temp_output(name, "copy", &*DEFAULT_IO_CONTEXT)?;
        let tmp_name = out.name().to_string();

        // last 8 bytes are checksum, which we write ourselves after copying
        // all bytes and confirming checksum:
        let meta_data = meta_data.ok_or_else(LuceneError::null_pointer)?;
        let bytes_to_copy = meta_data.length().wrapping_sub(8);

        if dest.is_verbose_files() {
            dest.message(&format!(
                "file {name}: start copying to tmp file {tmp_name} length={}",
                bytes_to_copy.wrapping_add(8)
            ));
        }

        let copy_start_ns = nano_time();
        dest.start_copy_file(name)?;
        Ok(Self {
            input,
            out: Arc::new(Mutex::new(out)),
            dest: Arc::downgrade(dest),
            name: name.to_string(),
            tmp_name,
            meta_data,
            bytes_to_copy,
            copy_start_ns,
            buffer,
            bytes_copied: AtomicI64::new(0),
        })
    }

    /// Transfers this file copy to another input, continuing where the first
    /// one left off. Both copies refer to the same open output: the caller
    /// lets go of `other` without closing it.
    ///
    /// Equivalent to `CopyOneFile(CopyOneFile, DataInput)`
    /// (`CopyOneFile.java:74`).
    pub fn transfer(other: &CopyOneFile, input: SharedDataInput) -> Self {
        Self {
            input,
            out: Arc::clone(&other.out),
            dest: Weak::clone(&other.dest),
            name: other.name.clone(),
            tmp_name: other.tmp_name.clone(),
            meta_data: Arc::clone(&other.meta_data),
            bytes_to_copy: other.bytes_to_copy,
            copy_start_ns: other.copy_start_ns,
            buffer: Arc::clone(&other.buffer),
            bytes_copied: AtomicI64::new(other.get_bytes_copied()),
        }
    }

    /// Equivalent to `close()` (`CopyOneFile.java:87`).
    ///
    /// # Errors
    ///
    /// Propagates what closing the output raises, and the
    /// `IllegalStateException` of [`ReplicaNode::finish_copy_file`].
    pub fn close(&self) -> Result<()> {
        lock(&self.out).close()?;
        replica(&self.dest)?.finish_copy_file(&self.name)
    }

    /// Copy another chunk of bytes, returning true once the copy is done.
    ///
    /// Equivalent to `visit()` (`CopyOneFile.java:94`).
    ///
    /// # Errors
    ///
    /// Java's `IOException` `file <name>: checksum mismatch after file copy`
    /// when bits flipped; otherwise propagates what reading the input and
    /// writing the output raise.
    pub fn visit(&self) -> Result<bool> {
        let dest = replica(&self.dest)?;
        // Copy up to 640 KB per visit:
        for _ in 0..10 {
            let bytes_left = self.bytes_to_copy.wrapping_sub(self.get_bytes_copied());
            if bytes_left == 0 {
                let checksum = lock(&self.out).checksum()?;
                if checksum != self.meta_data.checksum() {
                    // Bits flipped during copy!
                    dest.message(&format!(
                        "file {}: checksum mismatch after copy (bits flipped during network \
                         copy?) after-copy checksum={checksum} vs expected={}; cancel job",
                        self.tmp_name,
                        self.meta_data.checksum()
                    ));
                    return Err(self.checksum_mismatch());
                }

                // Paranoia: make sure the primary node is not smoking crack,
                // by somehow sending us an already corrupted file whose
                // checksum (in its footer) disagrees with reality:
                let actual_checksum_in = codec_util::read_be_long(&mut *lock(&self.input))?;
                if actual_checksum_in != checksum {
                    dest.message(&format!(
                        "file {}: checksum claimed by primary disagrees with the file's footer: \
                         claimed checksum={checksum} vs actual={actual_checksum_in}",
                        self.tmp_name
                    ));
                    return Err(self.checksum_mismatch());
                }
                codec_util::write_be_long(&mut **lock(&self.out), checksum)?;
                self.bytes_copied.fetch_add(8, Ordering::Relaxed);
                self.close()?;

                if dest.is_verbose_files() {
                    let millis = nano_time().wrapping_sub(self.copy_start_ns) as f64 / 1_000_000f64;
                    dest.message(&format!(
                        "file {}: done copying [{}, {}ms]",
                        self.name,
                        bytes_to_string(self.meta_data.length()),
                        format_fixed(millis, 3)
                    ));
                }

                return Ok(true);
            }

            {
                let mut buffer = lock(&self.buffer);
                // `(int) Math.min(bytesLeft, buffer.length)`.
                let to_copy = bytes_left.min(buffer.len() as i64);
                // Only a file shorter than its checksum has a negative rest:
                // the copy into Java's output buffer refuses it.
                let len = usize::try_from(to_copy).map_err(|_| {
                    LuceneError::unchecked(
                        "java.lang.ArrayIndexOutOfBoundsException",
                        format!("arraycopy: length {} is negative", to_copy as i32),
                    )
                })?;
                lock(&self.input).read_bytes(Some(&mut buffer[..]), 0, len)?;
                lock(&self.out).write_bytes(&buffer[..], 0, len)?;

                // TODO: rsync will fsync a range of the file; maybe we should
                // do that here for large files in case we crash/killed
                self.bytes_copied.fetch_add(to_copy, Ordering::Relaxed);
            }
        }

        Ok(false)
    }

    /// `new IOException("file " + name + ": checksum mismatch after file
    /// copy")` (`CopyOneFile.java:111,129`).
    fn checksum_mismatch(&self) -> LuceneError {
        std::io::Error::other(format!(
            "file {}: checksum mismatch after file copy",
            self.name
        ))
        .into()
    }

    /// Equivalent to `getBytesCopied()` (`CopyOneFile.java:156`).
    pub fn get_bytes_copied(&self) -> i64 {
        self.bytes_copied.load(Ordering::Relaxed)
    }
}
