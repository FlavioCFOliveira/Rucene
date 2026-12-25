//! Port of `org.apache.lucene.replicator.nrt.ReplicaFileDeleter`.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use rucene::error::{LuceneError, Result};
use rucene::store::Directory;
use rucene::util::file_deleter::{FileDeleter, MsgType};

use super::monitor::Monitor;
use super::node::Node;

/// Counts the references to the files of a replica's directory and deletes
/// the files that have none left.
///
/// Equivalent to the package-private class `ReplicaFileDeleter`
/// (`ReplicaFileDeleter.java:26`). It refers to its node weakly: the node
/// owns it.
pub struct ReplicaFileDeleter {
    file_deleter: Mutex<FileDeleter>,
    dir: Arc<dyn Directory>,
    node: Weak<dyn Node>,
    monitor: Monitor,
}

impl ReplicaFileDeleter {
    /// Equivalent to `ReplicaFileDeleter(Node, Directory)`
    /// (`ReplicaFileDeleter.java:31`).
    pub fn new(node: Weak<dyn Node>, dir: Arc<dyn Directory>) -> Self {
        let messages_to = Weak::clone(&node);
        let file_deleter = FileDeleter::new(
            Arc::clone(&dir),
            Some(Arc::new(move |msg_type, s: &str| {
                if msg_type == MsgType::File {
                    if let Some(node) = messages_to.upgrade() {
                        if node.is_verbose_files() {
                            node.message(s);
                        }
                    }
                }
            })),
        );
        Self {
            file_deleter: Mutex::new(file_deleter),
            dir,
            node,
            monitor: Monitor::new(),
        }
    }

    /// The wrapped deleter, for a caller that holds the monitor.
    fn file_deleter(&self) -> MutexGuard<'_, FileDeleter> {
        self.file_deleter
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Equivalent to `incRef(Collection<String>)`
    /// (`ReplicaFileDeleter.java:44`).
    pub fn inc_ref<S: AsRef<str>>(&self, file_names: impl IntoIterator<Item = S>) {
        let _guard = self.monitor.synchronized();
        self.file_deleter().inc_ref_files(file_names);
    }

    /// Equivalent to `decRef(Collection<String>)`
    /// (`ReplicaFileDeleter.java:48`).
    ///
    /// # Errors
    ///
    /// Propagates what [`FileDeleter::dec_ref_files`] raises.
    pub fn dec_ref<S: AsRef<str>>(&self, file_names: impl IntoIterator<Item = S>) -> Result<()> {
        let _guard = self.monitor.synchronized();
        self.file_deleter().dec_ref_files(file_names)
    }

    /// Equivalent to `getRefCount(String)` (`ReplicaFileDeleter.java:67`).
    pub fn get_ref_count(&self, file_name: &str) -> i32 {
        let _guard = self.monitor.synchronized();
        self.file_deleter().get_ref_count(file_name)
    }

    /// Equivalent to `deleteIfNoRef(String)` (`ReplicaFileDeleter.java:71`).
    ///
    /// # Errors
    ///
    /// Propagates what the delete raises.
    pub fn delete_if_no_ref(&self, file_name: &str) -> Result<()> {
        let _guard = self.monitor.synchronized();
        self.file_deleter().delete_file_if_no_ref(file_name)
    }

    /// Equivalent to `forceDeleteFile(String)` (`ReplicaFileDeleter.java:75`).
    ///
    /// # Errors
    ///
    /// Propagates what the delete raises.
    pub fn force_delete_file(&self, file_name: &str) -> Result<()> {
        let _guard = self.monitor.synchronized();
        self.file_deleter().force_delete(file_name)
    }

    /// Deletes every file of the directory that has no reference, except the
    /// write lock and `segments_file_name`, which may be `null`.
    ///
    /// Equivalent to `deleteUnknownFiles(String)`
    /// (`ReplicaFileDeleter.java:79`).
    ///
    /// # Errors
    ///
    /// Propagates what listing the directory and the deletes raise.
    pub fn delete_unknown_files(&self, segments_file_name: Option<&str>) -> Result<()> {
        let _guard = self.monitor.synchronized();
        let mut to_delete = self.file_deleter().get_unrefed_files();
        for file_name in self.dir.list_all()? {
            if !self.file_deleter().exists(&file_name)
                && file_name != "write.lock"
                && Some(file_name.as_str()) != segments_file_name
            {
                self.node
                    .upgrade()
                    .ok_or_else(|| LuceneError::already_closed("the node was dropped"))?
                    .message(&format!("will delete unknown file \"{file_name}\""));
                to_delete.insert(file_name);
            }
        }
        self.file_deleter().delete_files_if_no_ref(&to_delete)
    }
}
