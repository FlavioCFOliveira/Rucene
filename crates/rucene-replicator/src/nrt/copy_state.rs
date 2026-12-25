//! Port of `org.apache.lucene.replicator.nrt.CopyState`.

use std::fmt;
use std::sync::Arc;

use rucene::index::SharedSegmentInfos;
use rucene::util::java_collections::JavaHashSet;

use super::file_meta_data::FileMetaDataMap;

/// Holds incRef'd file level details for one point-in-time segment infos on
/// the primary node.
///
/// Equivalent to the record `CopyState` (`CopyState.java:31`), whose map and
/// set are unmodifiable views: here they are shared and never handed out for
/// change.
#[derive(Debug, Clone)]
pub struct CopyState {
    files: FileMetaDataMap,
    version: i64,
    gen: i64,
    infos_bytes: Vec<u8>,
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
        infos_bytes: Vec<u8>,
        completed_merge_files: Arc<JavaHashSet>,
        primary_gen: i64,
        infos: Option<SharedSegmentInfos>,
    ) -> Self {
        Self {
            files,
            version,
            gen,
            infos_bytes,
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

impl fmt::Display for CopyState {
    /// Equivalent to `toString()` (`CopyState.java:46`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CopyState(version={})", self.version)
    }
}
