//! Port of `org.apache.lucene.replicator.nrt.CopyState`.

use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use rucene::index::SharedSegmentInfos;
use rucene::util::java_collections::{java_string_hash_code, JavaHashSet};

use super::file_meta_data::{long_hash_code, FileMetaDataMap};
use crate::jdk::identity_hash_code;

/// Holds incRef'd file level details for one point-in-time segment infos on
/// the primary node.
///
/// Equivalent to the record `CopyState` (`CopyState.java:31`), whose map and
/// set are unmodifiable views: here they are shared and never handed out for
/// change. Its equality is the one Java gives a record: the map and the set by
/// their contents, `infosBytes` and `infos` by identity.
#[derive(Debug, Clone)]
pub struct CopyState {
    files: FileMetaDataMap,
    version: i64,
    gen: i64,
    infos_bytes: Arc<Vec<u8>>,
    completed_merge_files: Arc<JavaHashSet>,
    primary_gen: i64,
    infos: Option<SharedSegmentInfos>,
}

impl CopyState {
    /// Equivalent to the constructor (`CopyState.java:40`); `infos` is only
    /// non-null on the primary node. Java asserts that `completedMergeFiles`
    /// is not `null`; the type says so here.
    pub fn new(
        files: FileMetaDataMap,
        version: i64,
        gen: i64,
        infos_bytes: impl Into<Arc<Vec<u8>>>,
        completed_merge_files: Arc<JavaHashSet>,
        primary_gen: i64,
        infos: Option<SharedSegmentInfos>,
    ) -> Self {
        Self {
            files,
            version,
            gen,
            infos_bytes: infos_bytes.into(),
            completed_merge_files,
            primary_gen,
            infos,
        }
    }

    /// Equivalent to `files()` (`CopyState.java:32`).
    pub fn files(&self) -> &FileMetaDataMap {
        &self.files
    }

    /// Equivalent to `version()` (`CopyState.java:33`).
    pub fn version(&self) -> i64 {
        self.version
    }

    /// Equivalent to `gen()` (`CopyState.java:34`).
    pub fn gen(&self) -> i64 {
        self.gen
    }

    /// Equivalent to `infosBytes()` (`CopyState.java:35`).
    pub fn infos_bytes(&self) -> &[u8] {
        &self.infos_bytes
    }

    /// Equivalent to `completedMergeFiles()` (`CopyState.java:36`).
    pub fn completed_merge_files(&self) -> &Arc<JavaHashSet> {
        &self.completed_merge_files
    }

    /// Equivalent to `primaryGen()` (`CopyState.java:37`).
    pub fn primary_gen(&self) -> i64 {
        self.primary_gen
    }

    /// Only non-null on the primary node. Equivalent to `infos()`
    /// (`CopyState.java:38`).
    pub fn infos(&self) -> Option<&SharedSegmentInfos> {
        self.infos.as_ref()
    }
}

impl PartialEq for CopyState {
    /// Equivalent to the record's `equals(Object)`.
    fn eq(&self, other: &Self) -> bool {
        self.files == other.files
            && self.version == other.version
            && self.gen == other.gen
            && Arc::ptr_eq(&self.infos_bytes, &other.infos_bytes)
            && self.completed_merge_files == other.completed_merge_files
            && self.primary_gen == other.primary_gen
            && match (&self.infos, &other.infos) {
                (Some(infos), Some(other)) => SharedSegmentInfos::ptr_eq(infos, other),
                (None, None) => true,
                _ => false,
            }
    }
}

impl Eq for CopyState {}

impl Hash for CopyState {
    /// The combination `FileMetaData::hash_code` uses, over
    /// `AbstractMap.hashCode()` and `AbstractSet.hashCode()` for the files.
    /// `infosBytes` and `infos` add their identity hash code, 0 for `null`.
    fn hash<H: Hasher>(&self, state: &mut H) {
        let files = self.files.iter().fold(0i32, |sum, (name, meta_data)| {
            let value = meta_data.as_ref().map_or(0, |value| value.hash_code());
            sum.wrapping_add(java_string_hash_code(name) ^ value)
        });
        let completed_merge_files = self.completed_merge_files.iter().fold(0i32, |sum, name| {
            sum.wrapping_add(java_string_hash_code(name))
        });
        let hash = [
            long_hash_code(self.version),
            long_hash_code(self.gen),
            identity_hash_code(&self.infos_bytes),
            completed_merge_files,
            long_hash_code(self.primary_gen),
            self.infos
                .as_ref()
                .map_or(0, SharedSegmentInfos::identity_hash_code),
        ]
        .into_iter()
        .fold(files, |hash, component| {
            hash.wrapping_mul(31).wrapping_add(component)
        });
        state.write_i32(hash);
    }
}

impl fmt::Display for CopyState {
    /// Equivalent to `toString()` (`CopyState.java:46`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CopyState(version={})", self.version)
    }
}
