//! Port of `org.apache.lucene.replicator.nrt.FileMetaData`.

use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use rucene::util::java_collections::JavaHashMap;

use crate::jdk::identity_hash_code;

/// Java's `Map<String, FileMetaData>`: the files of a copy state or of a copy
/// job by name, in `java.util.HashMap` order. It is shared and never changed
/// after it is built.
///
/// A value is `None` for Java's `null`, which a node puts in the map for a file
/// it could not read when assertions are disabled (`PrimaryNode.java:312`,
/// `PreCopyMergedSegmentWarmer.java:54`). As in Java, the
/// `NullPointerException` arises where the value is used.
pub type FileMetaDataMap = Arc<JavaHashMap<Option<Arc<FileMetaData>>>>;

/// Holds metadata details about a single file that we use to confirm two
/// files (one remote, one local) are in fact "identical". Header and footer
/// of the file must be identical between primary and replica to consider the
/// files equal.
///
/// Equivalent to the record `FileMetaData` (`FileMetaData.java:31`). Its
/// equality is the one Java gives a record: the `byte[]` components are equal
/// when they are the same array, whatever they hold, so the arrays are shared
/// handles here.
#[derive(Debug, Clone)]
pub struct FileMetaData {
    header: Arc<Vec<u8>>,
    footer: Arc<Vec<u8>>,
    length: i64,
    checksum: i64,
}

impl FileMetaData {
    /// Equivalent to `new FileMetaData(byte[], byte[], long, long)`
    /// (`FileMetaData.java:31`). An array that another record holds too is
    /// passed as its shared handle.
    pub fn new(
        header: impl Into<Arc<Vec<u8>>>,
        footer: impl Into<Arc<Vec<u8>>>,
        length: i64,
        checksum: i64,
    ) -> Self {
        Self {
            header: header.into(),
            footer: footer.into(),
            length,
            checksum,
        }
    }

    /// Equivalent to the record's `hashCode()`: 31 times the hash of the
    /// components so far plus the hash of the next one, with the identity hash
    /// of each array.
    pub fn hash_code(&self) -> i32 {
        [
            identity_hash_code(&self.footer),
            long_hash_code(self.length),
            long_hash_code(self.checksum),
        ]
        .into_iter()
        .fold(identity_hash_code(&self.header), |hash, component| {
            hash.wrapping_mul(31).wrapping_add(component)
        })
    }

    /// Header of the file. Equivalent to `header()` (`FileMetaData.java:31`).
    pub fn header(&self) -> &[u8] {
        &self.header
    }

    /// Footer of the file. Equivalent to `footer()` (`FileMetaData.java:31`).
    pub fn footer(&self) -> &[u8] {
        &self.footer
    }

    /// Length of the file. Equivalent to `length()` (`FileMetaData.java:31`).
    pub fn length(&self) -> i64 {
        self.length
    }

    /// Used to ensure no bit flips when copying the file. Equivalent to
    /// `checksum()` (`FileMetaData.java:31`).
    pub fn checksum(&self) -> i64 {
        self.checksum
    }
}

/// `Long.hashCode(long)`.
pub(super) fn long_hash_code(value: i64) -> i32 {
    (value ^ ((value as u64) >> 32) as i64) as i32
}

impl PartialEq for FileMetaData {
    /// Equivalent to the record's `equals(Object)`.
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.header, &other.header)
            && Arc::ptr_eq(&self.footer, &other.footer)
            && self.length == other.length
            && self.checksum == other.checksum
    }
}

impl Eq for FileMetaData {}

impl Hash for FileMetaData {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_i32(self.hash_code());
    }
}

impl fmt::Display for FileMetaData {
    /// Equivalent to `toString()` (`FileMetaData.java:33`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "FileMetaData(length={} checksum={})",
            self.length, self.checksum
        )
    }
}
