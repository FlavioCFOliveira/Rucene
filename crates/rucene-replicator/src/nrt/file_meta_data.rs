//! Port of `org.apache.lucene.replicator.nrt.FileMetaData`.

use std::fmt;
use std::sync::Arc;

use rucene::util::java_collections::JavaHashMap;

/// Java's `Map<String, FileMetaData>`: the files of a copy state or of a copy
/// job by name, in `java.util.HashMap` order. It is shared and never changed
/// after it is built.
pub type FileMetaDataMap = Arc<JavaHashMap<Arc<FileMetaData>>>;

/// Holds metadata details about a single file that we use to confirm two
/// files (one remote, one local) are in fact "identical". Header and footer
/// of the file must be identical between primary and replica to consider the
/// files equal.
///
/// Equivalent to the record `FileMetaData` (`FileMetaData.java:31`).
#[derive(Debug, Clone)]
pub struct FileMetaData {
    header: Vec<u8>,
    footer: Vec<u8>,
    length: i64,
    checksum: i64,
}

impl FileMetaData {
    /// Equivalent to `new FileMetaData(byte[], byte[], long, long)`
    /// (`FileMetaData.java:31`).
    pub fn new(header: Vec<u8>, footer: Vec<u8>, length: i64, checksum: i64) -> Self {
        Self {
            header,
            footer,
            length,
            checksum,
        }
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
