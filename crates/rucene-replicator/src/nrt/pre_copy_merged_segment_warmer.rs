//! Port of `org.apache.lucene.replicator.nrt.PreCopyMergedSegmentWarmer`.

use std::fmt;
use std::sync::{Arc, Weak};

use rucene::error::{LuceneError, Result};
use rucene::index::index_reader::java_object_to_string;
use rucene::index::index_writer_config::MergedSegmentWarmer;
use rucene::index::LeafReader;
use rucene::util::java_collections::JavaHashMap;
use rucene::util::java_fmt::format_fixed;
use rucene::util::nano_time;

use super::file_meta_data::FileMetaData;
use super::primary_node::PrimaryNode;
use crate::jdk::{assertion_error, java_assert};

// TODO: or ... replica node can do merging locally?  tricky to keep things in
// sync, when one node merges more slowly than others...

/// A merged segment warmer that pre-copies the merged segment out to replicas
/// before primary cuts over to the merged segment. This ensures that NRT
/// reopen time on replicas is only in proportion to flushed segment sizes, not
/// merged segments.
///
/// Equivalent to the package-private class `PreCopyMergedSegmentWarmer`
/// (`PreCopyMergedSegmentWarmer.java:38`). It refers to the primary weakly:
/// the primary owns the writer, the writer its configuration, and the
/// configuration this warmer.
pub struct PreCopyMergedSegmentWarmer {
    primary: Weak<dyn PrimaryNode>,
}

impl PreCopyMergedSegmentWarmer {
    /// Equivalent to `PreCopyMergedSegmentWarmer(PrimaryNode)`
    /// (`PreCopyMergedSegmentWarmer.java:42`).
    pub fn new(primary: Weak<dyn PrimaryNode>) -> Self {
        Self { primary }
    }
}

impl fmt::Debug for PreCopyMergedSegmentWarmer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for PreCopyMergedSegmentWarmer {
    /// The class has no `toString()` of its own: Java prints its name and an
    /// identity hash, for which the port substitutes the object's address
    /// (see [`java_object_to_string`]).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&java_object_to_string(
            "org.apache.lucene.replicator.nrt.PreCopyMergedSegmentWarmer",
            self,
        ))
    }
}

impl MergedSegmentWarmer for PreCopyMergedSegmentWarmer {
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    /// Equivalent to `warm(LeafReader)`
    /// (`PreCopyMergedSegmentWarmer.java:46`).
    ///
    /// **Divergence from Lucene 10.6.1.** `assert metaData != null` is checked
    /// in every build. With assertions disabled Java puts the `null` in the
    /// map and fails later, where a replica's connection writes it; the map
    /// here has no `null` value.
    fn warm(&self, reader: &Arc<dyn LeafReader>) -> Result<()> {
        let primary = self
            .primary
            .upgrade()
            .ok_or_else(|| LuceneError::already_closed("the node was dropped"))?;
        let start_ns = nano_time();
        // `((SegmentReader) reader).getSegmentInfo()`.
        let info = reader
            .as_segment_reader()
            .ok_or_else(|| {
                LuceneError::unchecked(
                    "java.lang.ClassCastException",
                    format!(
                        "{reader} cannot be cast to class org.apache.lucene.index.SegmentReader"
                    ),
                )
            })?
            .get_segment_info();
        let mut files_meta_data: JavaHashMap<Arc<FileMetaData>> = JavaHashMap::new();
        for file_name in info.files_ordered()?.iter() {
            let meta_data = primary
                .read_local_file_meta_data(file_name)?
                .ok_or_else(|| assertion_error(""))?;
            java_assert!(!files_meta_data.contains_key(file_name));
            files_meta_data.insert(file_name.to_string(), meta_data);
        }
        let files_meta_data = Arc::new(files_meta_data);

        primary.pre_copy_merged_segment_files(info, &files_meta_data)?;
        let seconds = nano_time().wrapping_sub(start_ns) as f64 / 1_000_000_000f64;
        primary.message(&format!(
            "top: done warm merge {info}: took {} sec, {} MB",
            format_fixed(seconds, 3),
            format_fixed(info.size_in_bytes()? as f64 / 1024. / 1024., 1)
        ));
        primary
            .primary_core()
            .finished_merged_files
            .with(|files| files.extend(files_meta_data.keys().cloned()));
        Ok(())
    }
}
