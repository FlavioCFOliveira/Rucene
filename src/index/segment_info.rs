//! Segment metadata ported from `org.apache.lucene.index`.
//!
//! This module provides the data structures that identify a segment and carry
//! the context passed to every codec format during read and write operations.

#![deny(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::fmt::{self, Debug, Display, Formatter};
use std::sync::{Arc, RwLock};

use crate::codecs::Codec;
use crate::error::{LuceneError, Result};
use crate::index::index_file_names::{is_codec_file, IndexFileName, CODEC_FILE_PATTERN};
use crate::index::reader_context::IndexReaderContext;
use crate::index::IndexReader;
use crate::search::sort::{MissingValue, SortFieldKind, SortFieldType};
use crate::search::Sort;
use crate::store::Directory;
use crate::util::java_collections::{JavaHashSet, JavaIntHashMap, JavaStringMap};
use crate::util::string_helper::{StringHelper, ID_LENGTH};
use crate::util::NumericUtils;
use crate::util::Version;

pub use crate::codecs::state::{SegmentReadState, SegmentWriteState};

// -----------------------------------------------------------------------------
// SegmentInfo
// -----------------------------------------------------------------------------

/// Sentinel stored in [`SegmentInfo::max_doc`] while the document count is not
/// known yet.
///
/// Lucene's `SegmentInfo` constructor accepts `-1` and only
/// `SegmentInfo.maxDoc()` refuses to return it, because
/// `DocumentsWriterPerThread` builds its `SegmentInfo` before it knows how many
/// documents the segment will hold and calls `setMaxDoc` at flush time.
pub const UNSET_MAX_DOC: i32 = -1;

/// Metadata identifying a single segment.
///
/// Equivalent to `org.apache.lucene.index.SegmentInfo`.
pub struct SegmentInfo {
    /// Unique segment name in the directory.
    pub name: String,

    /// Directory where the segment resides.
    pub directory: Arc<dyn Directory>,

    /// Number of documents in the segment (deletions not taken into account).
    max_doc: i32,

    /// Lucene version that wrote the segment.
    version: Version,

    /// Minimum Lucene version that contributed documents to the segment, if known.
    min_version: Option<Version>,

    /// Whether the segment is stored as a compound file.
    is_compound_file: bool,

    /// Whether the segment contains block-joined documents.
    has_blocks: bool,

    /// Codec that wrote the segment.
    codec: Option<Arc<dyn Codec>>,

    /// Diagnostics saved when the segment was written.
    ///
    /// Carries an iteration order because `.si` does: it is serialised with
    /// `DataOutput.writeMapOfStrings`, which walks the map. Java holds the
    /// result of `Map.copyOf`, whose order is drawn per JVM run — see
    /// [`JavaStringMap::immutable_copy_of`] for what this port does instead and
    /// why nothing else is possible.
    diagnostics: JavaStringMap,

    /// Codec-private attributes.
    ///
    /// Starts as Java's `Map.copyOf` of the constructor argument and becomes a
    /// real `java.util.HashMap` the moment
    /// [`put_attribute`](Self::put_attribute) is called, exactly as
    /// `SegmentInfo.putAttribute` makes it one (`SegmentInfo.java:369-376`).
    /// The flush path always calls it — `Lucene90StoredFieldsFormat` records
    /// its mode there — so the map a written `.si` carries is the reproducible
    /// kind.
    attributes: RwLock<JavaStringMap>,

    /// 16-byte id that uniquely identifies this segment.
    id: [u8; ID_LENGTH],

    /// Sort order of the segment, if any: `None` for an unsorted segment, as
    /// Java's `indexSort` is `null` (`SegmentInfo.java:69`).
    index_sort: Option<Sort>,

    /// Files referenced by this segment.
    ///
    /// A `java.util.HashSet` with Java's iteration order, because
    /// `Lucene99SegmentInfoFormat.write` serialises it with
    /// `DataOutput.writeSetOfStrings` and `SegmentInfo.setFiles` builds it with
    /// `new HashSet<>()` plus one `add` per name (`SegmentInfo.java:309-320`).
    /// The names are held shared, so that the sets built from this one share
    /// them, as Java's do.
    files: RwLock<Option<JavaHashSet<IndexFileName>>>,
}

impl SegmentInfo {
    /// Sentinel value meaning a feature is absent.
    pub const NO: i32 = -1;

    /// Sentinel value meaning a feature is present.
    pub const YES: i32 = 1;

    /// Creates a new complete `SegmentInfo`.
    ///
    /// Like Java's constructor (`SegmentInfo.java:115-144`), it does not
    /// validate `max_doc`: any value is kept, `-1` meaning "not set yet".
    ///
    /// # Errors
    ///
    /// None today; the `Result` is kept for the callers.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        directory: Arc<dyn Directory>,
        version: Version,
        min_version: Option<Version>,
        name: String,
        max_doc: i32,
        is_compound_file: bool,
        has_blocks: bool,
        codec: Arc<dyn Codec>,
        diagnostics: HashMap<String, String>,
        id: [u8; ID_LENGTH],
        attributes: HashMap<String, String>,
        index_sort: Option<Sort>,
    ) -> Result<Self> {
        Ok(Self {
            directory,
            version,
            min_version,
            name,
            max_doc,
            is_compound_file,
            has_blocks,
            codec: Some(codec),
            diagnostics: JavaStringMap::immutable_copy_of(diagnostics),
            id,
            attributes: RwLock::new(JavaStringMap::immutable_copy_of(attributes)),
            index_sort,
            files: RwLock::new(None),
        })
    }

    /// Creates a new `SegmentInfo` without an associated codec.
    ///
    /// This is used by `SegmentInfoFormat::read` before the codec name has been
    /// resolved from the enclosing `SegmentInfos`. The codec must be set later
    /// with [`set_codec`](Self::set_codec).
    ///
    /// Like Java's constructor (`SegmentInfo.java:115-144`), it does not
    /// validate `max_doc`.
    ///
    /// # Errors
    ///
    /// None today; the `Result` is kept for the callers.
    #[allow(clippy::too_many_arguments)]
    pub fn new_without_codec(
        directory: Arc<dyn Directory>,
        version: Version,
        min_version: Option<Version>,
        name: String,
        max_doc: i32,
        is_compound_file: bool,
        has_blocks: bool,
        diagnostics: HashMap<String, String>,
        id: [u8; ID_LENGTH],
        attributes: HashMap<String, String>,
        index_sort: Option<Sort>,
    ) -> Result<Self> {
        Ok(Self {
            directory,
            version,
            min_version,
            name,
            max_doc,
            is_compound_file,
            has_blocks,
            codec: None,
            diagnostics: JavaStringMap::immutable_copy_of(diagnostics),
            id,
            attributes: RwLock::new(JavaStringMap::immutable_copy_of(attributes)),
            index_sort,
            files: RwLock::new(None),
        })
    }

    /// Returns the number of documents in the segment.
    ///
    /// # Errors
    ///
    /// Returns `LuceneErrorKind::IllegalState` if `max_doc` has not been set.
    pub fn max_doc(&self) -> Result<i32> {
        // `if (this.maxDoc == -1)` (`SegmentInfo.java:189-194`).
        if self.max_doc == UNSET_MAX_DOC {
            return Err(LuceneError::illegal_state(
                "maxDoc isn't set yet".to_string(),
            ));
        }
        Ok(self.max_doc)
    }

    /// Sets the number of documents in the segment.
    ///
    /// Equivalent to `SegmentInfo.setMaxDoc` (`SegmentInfo.java:197-203`),
    /// package-private in Java.
    ///
    /// # Errors
    ///
    /// Returns `LuceneErrorKind::IllegalState` if `max_doc` was already set (is
    /// not `-1`).
    pub fn set_max_doc(&mut self, max_doc: i32) -> Result<()> {
        if self.max_doc != -1 {
            return Err(LuceneError::illegal_state(format!(
                "maxDoc was already set: this.maxDoc={} vs maxDoc={max_doc}",
                self.max_doc
            )));
        }
        self.max_doc = max_doc;
        Ok(())
    }

    /// Returns the version of the code that wrote the segment.
    pub fn version(&self) -> Version {
        self.version
    }

    /// Returns the minimum version that contributed documents, if known.
    pub fn min_version(&self) -> Option<Version> {
        self.min_version
    }

    /// Records the minimum version that contributed documents to this segment.
    ///
    /// Java has no setter: `SegmentMerger`'s constructor assigns the
    /// package-private field `segmentInfo.minVersion` directly
    /// (`SegmentMerger.java:78-91`). Rust has no package visibility, so the
    /// assignment goes through this crate-private method, which only that
    /// constructor calls.
    pub(crate) fn set_min_version(&mut self, min_version: Option<Version>) {
        self.min_version = min_version;
    }

    /// Returns the 16-byte segment id.
    pub fn id(&self) -> [u8; ID_LENGTH] {
        self.id
    }

    /// Returns whether this segment is stored as a compound file.
    pub fn get_use_compound_file(&self) -> bool {
        self.is_compound_file
    }

    /// Sets whether this segment is stored as a compound file.
    pub fn set_use_compound_file(&mut self, is_compound_file: bool) {
        self.is_compound_file = is_compound_file;
    }

    /// Returns whether this segment contains block-joined documents.
    pub fn get_has_blocks(&self) -> bool {
        self.has_blocks
    }

    /// Marks this segment as containing block-joined documents.
    pub fn set_has_blocks(&mut self) {
        self.has_blocks = true;
    }

    /// Returns the codec that wrote this segment.
    pub fn codec(&self) -> Option<Arc<dyn Codec>> {
        self.codec.clone()
    }

    /// Sets the codec for this segment. Can only be called once.
    ///
    /// Equivalent to `SegmentInfo.setCodec` (`SegmentInfo.java:175-181`);
    /// `None` stands for Java's `null`.
    ///
    /// # Errors
    ///
    /// [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) `"codec must be non-null"` when
    /// `codec` is `None`.
    pub fn set_codec(&mut self, codec: Option<Arc<dyn Codec>>) -> Result<()> {
        debug_assert!(self.codec.is_none());
        let Some(codec) = codec else {
            return Err(LuceneError::illegal_argument(
                "codec must be non-null".to_string(),
            ));
        };
        self.codec = Some(codec);
        Ok(())
    }

    /// Returns the diagnostics map, iteration order included.
    ///
    /// Equivalent to `SegmentInfo.getDiagnostics()`, which returns the
    /// immutable map itself (`SegmentInfo.java:106-108`).
    pub fn get_diagnostics(&self) -> &JavaStringMap {
        &self.diagnostics
    }

    /// Replaces the diagnostics map with a copy of the provided one.
    ///
    /// Equivalent to `SegmentInfo.setDiagnostics`, which stores
    /// `Map.copyOf(diagnostics)` (`SegmentInfo.java:86-88`).
    pub fn set_diagnostics(&mut self, diagnostics: HashMap<String, String>) {
        self.diagnostics = JavaStringMap::immutable_copy_of(diagnostics);
    }

    /// Adds or overwrites entries from `diagnostics`.
    ///
    /// Equivalent to `SegmentInfo.addDiagnostics`, which copies the current
    /// diagnostics into a `HashMap`, puts the new entries over it and hands the
    /// result back to `setDiagnostics` (`SegmentInfo.java:98-103`).
    pub fn add_diagnostics(&mut self, diagnostics: HashMap<String, String>) {
        let mut merged: HashMap<String, String> = self.diagnostics.to_std();
        merged.extend(diagnostics);
        self.set_diagnostics(merged);
    }

    /// Returns a codec attribute, if present.
    pub fn get_attribute(&self, key: &str) -> Option<String> {
        self.attributes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned()
    }

    /// Stores a codec attribute, returning the previous value if any.
    pub fn put_attribute(
        &self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Option<String> {
        // `SegmentInfo.putAttribute` (`SegmentInfo.java:369-376`) replaces the
        // map rather than mutating it: `new HashMap<>(attributes)`, put, then
        // swap in an unmodifiable view of the copy. The copy constructor's
        // pre-sizing is what fixes the resulting iteration order.
        let mut guard = self
            .attributes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut new_map = guard.to_java_hash_map();
        let old_value = new_map.insert(key.into(), value.into());
        *guard = JavaStringMap::Hash(new_map);
        old_value
    }

    /// Returns a copy of the codec attributes map, without its iteration order.
    pub fn get_attributes(&self) -> HashMap<String, String> {
        self.attributes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .to_std()
    }

    /// Returns a copy of the codec attributes map, iteration order included.
    ///
    /// Equivalent to `SegmentInfo.getAttributes()`, which returns the internal
    /// map itself (`SegmentInfo.java:384-386`).
    pub fn get_attributes_ordered(&self) -> JavaStringMap {
        self.attributes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Returns the index sort for this segment, `None` when it is unsorted.
    ///
    /// Equivalent to `SegmentInfo.getIndexSort()`, which returns `null` for
    /// an unsorted segment.
    pub fn index_sort(&self) -> Option<&Sort> {
        self.index_sort.as_ref()
    }

    /// Replaces the index sort for this segment.
    pub fn set_index_sort(&mut self, sort: Option<Sort>) {
        self.index_sort = sort;
    }

    /// Returns the files referenced by this segment.
    ///
    /// # Errors
    ///
    /// Returns `LuceneErrorKind::IllegalState` if the file set has not been computed.
    pub fn files(&self) -> Result<HashSet<String>> {
        Ok(self.files_ordered()?.to_std())
    }

    /// Returns the files referenced by this segment, iteration order included.
    ///
    /// Equivalent to `SegmentInfo.files()`, which returns an unmodifiable view
    /// of the `HashSet` itself (`SegmentInfo.java:205-212`); this is the one
    /// `Lucene99SegmentInfoFormat.write` needs, because the order reaches the
    /// file.
    ///
    /// # Errors
    ///
    /// Returns `LuceneErrorKind::IllegalState` if the file set has not been
    /// computed.
    pub fn files_ordered(&self) -> Result<JavaHashSet> {
        // A copy of the set, its table and order included, holding `String`s.
        self.with_files(|files| files.map_elements(|name| name.as_str().to_owned()))
    }

    /// Runs `read` over the files referenced by this segment, in place.
    ///
    /// Equivalent to reading `SegmentInfo.files()`, an unmodifiable view of
    /// the `HashSet` itself (`SegmentInfo.java:205-212`): nothing is copied.
    ///
    /// # Errors
    ///
    /// Returns `LuceneErrorKind::IllegalState` if the file set has not been
    /// computed.
    pub(crate) fn with_files<R>(
        &self,
        read: impl FnOnce(&JavaHashSet<IndexFileName>) -> R,
    ) -> Result<R> {
        let files = self
            .files
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match files.as_ref() {
            Some(f) => Ok(read(f)),
            None => Err(LuceneError::illegal_state(format!(
                "files were not computed yet; segment={} maxDoc={}",
                self.name, self.max_doc
            ))),
        }
    }

    /// Replaces the set of files referenced by this segment.
    ///
    /// Equivalent to `SegmentInfo.setFiles(Collection<String>)`
    /// (`SegmentInfo.java:309-320`): the set is replaced by a new, empty
    /// `HashSet`, then `addFiles` validates every name with
    /// [`check_file_names`](Self::check_file_names) and adds each one, in the
    /// argument's iteration order, renamed with
    /// [`named_for_this_segment`](Self::named_for_this_segment). As in Java, a
    /// rejected name leaves the segment with the new, empty set.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when a name is not a codec
    /// file name or ends with `.tmp`, with Java's message.
    pub fn set_files<I>(&self, files: I) -> Result<()>
    where
        I: IntoIterator<Item = String>,
    {
        let files: Vec<String> = files.into_iter().collect();
        // `setFiles = new HashSet<>()`.
        *self
            .files
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(JavaHashSet::default());
        // `addFiles(files)`.
        self.add_files(&files)
    }

    /// Rejects any file name that is not a well-formed codec file name.
    ///
    /// Equivalent to the private `org.apache.lucene.index.SegmentInfo#checkFileNames`,
    /// which `addFiles` and `addFile` call before recording a name. A name has
    /// to match `IndexFileNames.CODEC_FILE_PATTERN` — ported as
    /// [`is_codec_file`] — and may not end in `.tmp`, whatever its case.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) for the first offending name,
    /// where Java throws `IllegalArgumentException`.
    pub fn check_file_names<'a, I>(files: I) -> Result<()>
    where
        I: IntoIterator<Item = &'a String>,
    {
        for file in files {
            if !is_codec_file(file) {
                return Err(LuceneError::illegal_argument(format!(
                    "invalid codec filename '{file}', must match: {CODEC_FILE_PATTERN}"
                )));
            }
            if file.to_lowercase().ends_with(".tmp") {
                return Err(LuceneError::illegal_argument(format!(
                    "invalid codec filename '{file}', cannot end with .tmp extension"
                )));
            }
        }
        Ok(())
    }

    /// Adds files to the set referenced by this segment.
    ///
    /// Equivalent to `SegmentInfo.addFiles(Collection<String>)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when a name fails
    /// [`check_file_names`](Self::check_file_names), which is where Java throws.
    pub fn add_files(&self, files: &[String]) -> Result<()> {
        Self::check_file_names(files)?;
        let mut guard = self
            .files
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.as_mut() {
            Some(set) => {
                for f in files {
                    set.insert(self.shared_name_for_this_segment(f));
                }
            }
            None => {
                let mut set = JavaHashSet::default();
                for f in files {
                    set.insert(self.shared_name_for_this_segment(f));
                }
                *guard = Some(set);
            }
        }
        Ok(())
    }

    /// Adds a single file to the set referenced by this segment.
    ///
    /// Equivalent to `SegmentInfo.addFile(String)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when the name fails
    /// [`check_file_names`](Self::check_file_names).
    pub fn add_file(&self, file: String) -> Result<()> {
        self.add_files(&[file])
    }

    /// Strips any segment name from `file` and renames it with this segment's name.
    pub fn named_for_this_segment(&self, file: &str) -> String {
        // PERF: sized once, as Java's `name + IndexFileNames.stripSegmentName(file)`
        // is; `format!` grew it.
        [self.name.as_str(), strip_segment_name(file)].concat()
    }

    /// [`named_for_this_segment`](Self::named_for_this_segment), held shared:
    /// the name `addFiles` and `addFile` record (`SegmentInfo.java:315-326`).
    fn shared_name_for_this_segment(&self, file: &str) -> IndexFileName {
        let stripped = strip_segment_name(file);
        // PERF: a file that already carries this segment's name is
        // `name + stripSegmentName(file)` itself, so it is shared directly:
        // one allocation per name, as the concatenation made.
        if file.len() == self.name.len() + stripped.len() && file.starts_with(self.name.as_str()) {
            IndexFileName::shared(file)
        } else {
            IndexFileName::shared(&self.named_for_this_segment(file))
        }
    }

    /// Returns a short debug representation, optionally including a deletion count.
    ///
    /// Equivalent to `SegmentInfo.toString(int)`.
    pub fn to_string_with_del_count(&self, del_count: i32) -> String {
        let mut s = String::new();
        s.push_str(&self.name);
        s.push('(');
        s.push_str(&self.version.to_string());
        s.push(')');
        s.push(':');
        s.push(if self.is_compound_file { 'c' } else { 'C' });
        s.push_str(&self.max_doc.to_string());
        if del_count != 0 {
            s.push('/');
            s.push_str(&del_count.to_string());
        }
        s
    }

    /// Returns the long-form description the info stream logs when a segment is
    /// first written or read.
    ///
    /// Equivalent to `SegmentInfo.toStringVerbose()`, which appends the index
    /// sort, the diagnostics and the codec attributes to
    /// [`to_string_with_del_count(0)`](Self::to_string_with_del_count), each in
    /// `:[name=value]` form and each omitted when it is absent or empty.
    ///
    /// The two maps render as `java.util.AbstractMap.toString()` does, in their
    /// own iteration order — which is why they are held as
    /// [`JavaStringMap`] rather
    /// than as a Rust `HashMap`. For a map built by `Map.copyOf`, that order is
    /// the one already declared on
    /// [`JavaStringMap::immutable_copy_of`](crate::util::java_collections::JavaStringMap::immutable_copy_of):
    /// Java's is decided by a per-JVM salt and differs between two runs of
    /// Lucene itself, so this port sorts. The entries are identical; only their
    /// order inside the braces differs.
    ///
    /// Java guards the sort with `indexSort != null`.
    pub fn to_string_verbose(&self) -> String {
        let mut s = self.to_string_with_del_count(0);
        if let Some(index_sort) = self.index_sort.as_ref() {
            s.push_str(":[indexSort=");
            s.push_str(&index_sort.to_string());
            s.push(']');
        }
        if !self.diagnostics.is_empty() {
            s.push_str(":[diagnostics=");
            s.push_str(&self.diagnostics.to_string());
            s.push(']');
        }
        let attributes = self
            .attributes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !attributes.is_empty() {
            s.push_str(":[attributes=");
            s.push_str(&attributes.to_string());
            s.push(']');
        }
        s
    }
}

impl Debug for SegmentInfo {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("SegmentInfo")
            .field("name", &self.name)
            .field("max_doc", &self.max_doc)
            .field("version", &self.version)
            .field("is_compound_file", &self.is_compound_file)
            .field("has_blocks", &self.has_blocks)
            .finish()
    }
}

impl Clone for SegmentInfo {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            directory: Arc::clone(&self.directory),
            max_doc: self.max_doc,
            version: self.version,
            min_version: self.min_version,
            is_compound_file: self.is_compound_file,
            has_blocks: self.has_blocks,
            codec: self.codec.clone(),
            diagnostics: self.diagnostics.clone(),
            id: self.id,
            attributes: RwLock::new(self.get_attributes_ordered()),
            index_sort: self.index_sort.clone(),
            files: RwLock::new(
                self.files
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            ),
        }
    }
}

impl PartialEq for SegmentInfo {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.directory, &other.directory) && self.name == other.name
    }
}

impl Eq for SegmentInfo {}

impl std::hash::Hash for SegmentInfo {
    /// Equivalent to `org.apache.lucene.index.SegmentInfo#hashCode`, which is
    /// `dir.hashCode() + name.hashCode()`.
    ///
    /// The hash has to agree with [`PartialEq`], which compares the directory
    /// by pointer identity and the name by value, so the directory contributes
    /// its address — Java's `Directory` does not override `hashCode` either,
    /// so its contribution is identity there too.
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_usize(Arc::as_ptr(&self.directory) as *const () as usize);
        self.name.hash(state);
    }
}

/// Strips the leading segment name from a file name, leaving the extension suffix.
///
/// Equivalent to `org.apache.lucene.index.IndexFileNames.stripSegmentName`
/// (`IndexFileNames.java:119-143`): the boundary is the first `'_'` found
/// from the *second* character on — so a generation or codec suffix such as
/// `_1_Lucene90_0.dvd` is kept — or else the first `'.'`. This forwards to
/// [`index_file_names::strip_segment_name`](crate::index::index_file_names::strip_segment_name),
/// which reproduces it.
fn strip_segment_name(name: &str) -> &str {
    crate::index::index_file_names::strip_segment_name(name)
}

// -----------------------------------------------------------------------------
// SegmentCommitInfo
// -----------------------------------------------------------------------------

/// Embeds a read-only `SegmentInfo` and adds per-commit fields.
///
/// Equivalent to `org.apache.lucene.index.SegmentCommitInfo`.
///
/// Java's object is shared by reference: `IndexWriter`'s `SegmentInfos`, the
/// `ReaderPool`'s `ReadersAndUpdates` and any caller holding the commit info
/// see one object, whose generations, counts and update files advance in
/// place (`ReadersAndUpdates.java:318-335, 903-1012`). Here the per-commit
/// state lives behind one shared [`Arc`], so [`Clone`] hands out another
/// reference to the same object — every holder sees every change, as in
/// Java — and [`java_clone`](Self::java_clone) is Java's `clone()`
/// (`SegmentCommitInfo.java:426-448`), a new object with copied state.
/// Equality is identity, as Java's `SegmentCommitInfo` does not override
/// `equals`.
pub struct SegmentCommitInfo {
    /// The `SegmentInfo` wrapped by this commit info.
    ///
    /// Java's `public final SegmentInfo info` (`SegmentCommitInfo.java:38`)
    /// is a reference that `clone()` passes on (`SegmentCommitInfo.java:427-430`),
    /// so every commit info over one segment holds the one `SegmentInfo`; the
    /// [`Arc`] is that reference, which [`Clone`] and
    /// [`java_clone`](Self::java_clone) share. The setters that take
    /// `&mut SegmentInfo` reach it through [`Arc::make_mut`], which writes in
    /// place when this is the only holder and into a private copy otherwise.
    pub info: Arc<SegmentInfo>,

    /// The per-commit state every holder of this object shares.
    state: Arc<std::sync::Mutex<CommitState>>,
}

/// The mutable fields of a [`SegmentCommitInfo`].
#[derive(Debug)]
struct CommitState {
    /// 16-byte id identifying this segment commit.
    id: [u8; ID_LENGTH],
    /// Number of hard-deleted documents.
    del_count: i32,
    /// Number of soft-deleted documents that are not also hard-deleted.
    soft_del_count: i32,
    /// Generation number of the live docs file, or -1 if no deletes.
    del_gen: i64,
    /// Normally `1 + del_gen`, unless a write failed.
    next_write_del_gen: i64,
    /// Generation number of the field infos update file, or -1 if no updates.
    field_infos_gen: i64,
    /// Normally `1 + field_infos_gen`, unless a write failed.
    next_write_field_infos_gen: i64,
    /// Generation number of the doc values update file, or -1 if no updates.
    doc_values_gen: i64,
    /// Normally `1 + doc_values_gen`, unless a write failed.
    next_write_doc_values_gen: i64,
    /// `Map<Integer, Set<String>> dvUpdatesFiles = new HashMap<>()`: the
    /// doc-values update files of each field, by field number.
    /// `SegmentInfos.write` iterates it, so its bucket order reaches
    /// `segments_N`; [`JavaIntHashMap`] reproduces it.
    dv_updates_files: JavaIntHashMap<JavaHashSet>,
    /// `Map<Integer, long[]> dvOverlays = new HashMap<>()`: the sparse
    /// doc-values overlay of each field, field number to `{baseGen,
    /// deltaGenNewestFirst...}`, where a `baseGen` of `-1` stands for the
    /// core column. A field using the classic single-generation column has no
    /// entry.
    dv_overlays: JavaIntHashMap<Vec<i64>>,
    /// Field infos update files.
    field_infos_files: JavaHashSet,
    /// Cached total size in bytes, or -1.
    size_in_bytes: i64,
    /// Buffered deletes generation, or -1.
    buffered_deletes_gen: i64,
}

impl CommitState {
    /// `generationAdvanced()` (`SegmentCommitInfo.java:457-460`).
    fn generation_advanced(&mut self) {
        self.size_in_bytes = -1;
        self.id = StringHelper::random_id();
    }
}

impl SegmentCommitInfo {
    /// Creates a commit info.
    ///
    /// Equivalent to `SegmentCommitInfo(SegmentInfo, int, int, long, long,
    /// long, byte[])`.
    ///
    /// # Errors
    ///
    /// Currently infallible; the `Result` is kept because the equivalent Java
    /// constructor can throw and because the callers of this constructor sit on
    /// fallible paths.
    pub fn new(
        info: impl Into<Arc<SegmentInfo>>,
        del_count: i32,
        soft_del_count: i32,
        del_gen: i64,
        field_infos_gen: i64,
        doc_values_gen: i64,
        id: [u8; ID_LENGTH],
    ) -> Result<Self> {
        Ok(Self {
            info: info.into(),
            state: Arc::new(std::sync::Mutex::new(CommitState {
                id,
                del_count,
                soft_del_count,
                del_gen,
                next_write_del_gen: if del_gen == -1 { 1 } else { del_gen + 1 },
                field_infos_gen,
                next_write_field_infos_gen: if field_infos_gen == -1 {
                    1
                } else {
                    field_infos_gen + 1
                },
                doc_values_gen,
                next_write_doc_values_gen: if doc_values_gen == -1 {
                    1
                } else {
                    doc_values_gen + 1
                },
                dv_updates_files: JavaIntHashMap::new(),
                dv_overlays: JavaIntHashMap::new(),
                field_infos_files: JavaHashSet::new(),
                size_in_bytes: -1,
                buffered_deletes_gen: -1,
            })),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, CommitState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Java's `clone()` (`SegmentCommitInfo.java:426-448`): a new object over
    /// the same `SegmentInfo`, with the counts and generations copied, the
    /// id kept, a deep copy of the doc-values update files and overlays, and a
    /// copy of the field-infos files.
    pub fn java_clone(&self) -> Self {
        let state = self.state();
        let mut dv_updates_files = JavaIntHashMap::new();
        // a fresh map receiving `new HashSet<>(value)` per entry in
        // `entrySet()` order (`SegmentCommitInfo.java:439-441`).
        for (field_number, set) in state.dv_updates_files.iter() {
            dv_updates_files.insert(field_number, JavaHashSet::from_collection(set.clone()));
        }
        // likewise one `put` of a copied array per overlay
        // (`SegmentCommitInfo.java:444-446`).
        let mut dv_overlays = JavaIntHashMap::new();
        for (field_number, packed) in state.dv_overlays.iter() {
            dv_overlays.insert(field_number, packed.clone());
        }
        let copy = CommitState {
            id: state.id,
            del_count: state.del_count,
            soft_del_count: state.soft_del_count,
            del_gen: state.del_gen,
            next_write_del_gen: state.next_write_del_gen,
            field_infos_gen: state.field_infos_gen,
            next_write_field_infos_gen: state.next_write_field_infos_gen,
            doc_values_gen: state.doc_values_gen,
            next_write_doc_values_gen: state.next_write_doc_values_gen,
            dv_updates_files,
            dv_overlays,
            field_infos_files: state.field_infos_files.clone(),
            // The new object's field initialisers: `sizeInBytes = -1` and
            // `bufferedDeletesGen = -1` (`SegmentCommitInfo.java:84,88`);
            // `clone()` copies neither.
            size_in_bytes: -1,
            buffered_deletes_gen: -1,
        };
        Self {
            // PERF: `new SegmentCommitInfo(info, ...)` shares `info`
            // (`SegmentCommitInfo.java:427-430`); a deep copy cost its name,
            // diagnostics, attributes and files.
            info: Arc::clone(&self.info),
            state: Arc::new(std::sync::Mutex::new(copy)),
        }
    }

    /// Returns the id identifying this segment commit.
    pub fn id(&self) -> [u8; ID_LENGTH] {
        self.state().id
    }

    /// Returns the number of hard-deleted documents.
    pub fn get_del_count(&self) -> i32 {
        self.state().del_count
    }

    /// Sets the number of hard-deleted documents.
    pub fn set_del_count(&self, del_count: i32) -> Result<()> {
        let max_doc = self.info.max_doc()?;
        let mut state = self.state();
        if del_count < 0 || del_count > max_doc {
            return Err(LuceneError::illegal_argument(format!(
                "invalid delCount={del_count} (maxDoc={max_doc})"
            )));
        }
        debug_assert!(
            state.soft_del_count + del_count <= max_doc,
            "maxDoc={max_doc},delCount={del_count},softDelCount={}",
            state.soft_del_count
        );
        state.del_count = del_count;
        Ok(())
    }

    /// Returns the number of soft-deleted documents not also hard-deleted.
    pub fn get_soft_del_count(&self) -> i32 {
        self.state().soft_del_count
    }

    /// Sets the number of soft-deleted documents.
    pub fn set_soft_del_count(&self, soft_del_count: i32) -> Result<()> {
        let max_doc = self.info.max_doc()?;
        let mut state = self.state();
        if soft_del_count < 0 || soft_del_count > max_doc {
            return Err(LuceneError::illegal_argument(format!(
                "invalid softDelCount={soft_del_count} (maxDoc={max_doc})"
            )));
        }
        debug_assert!(
            soft_del_count + state.del_count <= max_doc,
            "maxDoc={max_doc},delCount={},softDelCount={soft_del_count}",
            state.del_count
        );
        state.soft_del_count = soft_del_count;
        Ok(())
    }

    /// Returns true if there are any deletions for this segment commit.
    pub fn has_deletions(&self) -> bool {
        self.state().del_gen != -1
    }

    /// Returns true if there are any field updates for this segment commit.
    pub fn has_field_updates(&self) -> bool {
        self.state().field_infos_gen != -1
    }

    /// Returns the live docs file generation.
    pub fn get_del_gen(&self) -> i64 {
        self.state().del_gen
    }

    /// Returns the next available live docs file generation.
    ///
    /// Equivalent to `SegmentCommitInfo.getNextWriteDelGen()`.
    pub fn get_next_write_del_gen(&self) -> i64 {
        self.state().next_write_del_gen
    }

    /// Advances the live docs generation after a successful write.
    pub fn advance_del_gen(&self) {
        let mut state = self.state();
        state.del_gen = state.next_write_del_gen;
        state.next_write_del_gen = state.del_gen + 1;
        state.generation_advanced();
    }

    /// Advances the next-write live docs generation after a failed write.
    pub fn advance_next_write_del_gen(&self) {
        self.state().next_write_del_gen += 1;
    }

    /// Returns the next available live docs file generation.
    ///
    /// Equivalent to the public `SegmentCommitInfo.getNextDelGen()`, which
    /// reads the same `nextWriteDelGen` field as the package-private
    /// [`get_next_write_del_gen`](Self::get_next_write_del_gen). Lucene
    /// declares both: the public one is what a codec calls, the other is the
    /// package-private spelling `IndexFileDeleter` uses.
    pub fn get_next_del_gen(&self) -> i64 {
        self.state().next_write_del_gen
    }

    /// Sets the next available live docs file generation.
    ///
    /// Equivalent to `SegmentCommitInfo.setNextWriteDelGen`.
    pub fn set_next_write_del_gen(&self, v: i64) {
        self.state().next_write_del_gen = v;
    }

    /// Returns the field infos update file generation.
    pub fn get_field_infos_gen(&self) -> i64 {
        self.state().field_infos_gen
    }

    /// Returns the next available field infos update generation.
    ///
    /// Equivalent to `SegmentCommitInfo.getNextWriteFieldInfosGen()`.
    pub fn get_next_write_field_infos_gen(&self) -> i64 {
        self.state().next_write_field_infos_gen
    }

    /// Advances the field infos generation after a successful write.
    pub fn advance_field_infos_gen(&self) {
        let mut state = self.state();
        state.field_infos_gen = state.next_write_field_infos_gen;
        state.next_write_field_infos_gen = state.field_infos_gen + 1;
        state.generation_advanced();
    }

    /// Advances the next-write field infos generation after a failed write.
    pub fn advance_next_write_field_infos_gen(&self) {
        self.state().next_write_field_infos_gen += 1;
    }

    /// Returns the next available field infos update generation.
    ///
    /// Equivalent to the public `SegmentCommitInfo.getNextFieldInfosGen()`,
    /// the counterpart of the package-private
    /// [`get_next_write_field_infos_gen`](Self::get_next_write_field_infos_gen)
    /// over the same field.
    pub fn get_next_field_infos_gen(&self) -> i64 {
        self.state().next_write_field_infos_gen
    }

    /// Sets the next available field infos update generation.
    ///
    /// Equivalent to `SegmentCommitInfo.setNextWriteFieldInfosGen`.
    pub fn set_next_write_field_infos_gen(&self, v: i64) {
        self.state().next_write_field_infos_gen = v;
    }

    /// Returns the doc values update file generation.
    pub fn get_doc_values_gen(&self) -> i64 {
        self.state().doc_values_gen
    }

    /// Returns the next available doc values update generation.
    ///
    /// Equivalent to `SegmentCommitInfo.getNextWriteDocValuesGen()`.
    pub fn get_next_write_doc_values_gen(&self) -> i64 {
        self.state().next_write_doc_values_gen
    }

    /// Advances the doc values generation after a successful write.
    pub fn advance_doc_values_gen(&self) {
        let mut state = self.state();
        state.doc_values_gen = state.next_write_doc_values_gen;
        state.next_write_doc_values_gen = state.doc_values_gen + 1;
        state.generation_advanced();
    }

    /// Advances the next-write doc values generation after a failed write.
    pub fn advance_next_write_doc_values_gen(&self) {
        self.state().next_write_doc_values_gen += 1;
    }

    /// Returns the next available doc values update generation.
    ///
    /// Equivalent to the public `SegmentCommitInfo.getNextDocValuesGen()`, the
    /// counterpart of the package-private
    /// [`get_next_write_doc_values_gen`](Self::get_next_write_doc_values_gen)
    /// over the same field.
    pub fn get_next_doc_values_gen(&self) -> i64 {
        self.state().next_write_doc_values_gen
    }

    /// Sets the next available doc values update generation.
    ///
    /// Equivalent to `SegmentCommitInfo.setNextWriteDocValuesGen`.
    pub fn set_next_write_doc_values_gen(&self, v: i64) {
        self.state().next_write_doc_values_gen = v;
    }

    /// Returns the per-field doc values update files, in Java's
    /// `HashMap<Integer, Set<String>>` order.
    ///
    /// Java returns its unmodifiable view of the map; the port returns a
    /// snapshot of it, as the map is shared by every holder.
    pub fn get_doc_values_updates_files(&self) -> JavaIntHashMap<JavaHashSet> {
        self.state().dv_updates_files.clone()
    }

    /// Sets the per-field doc values update files.
    pub fn set_doc_values_updates_files<M, I>(&self, files: M)
    where
        M: IntoIterator<Item = (i32, I)>,
        I: IntoIterator<Item = String>,
    {
        let mut renamed_files: Vec<(i32, JavaHashSet)> = Vec::new();
        for (field_number, set) in files {
            // `new HashSet<>()` then one renamed `add` per file, in the
            // argument's order (`SegmentCommitInfo.java:130-179`).
            let mut renamed = JavaHashSet::new();
            for f in set {
                renamed.insert(self.info.named_for_this_segment(&f));
            }
            renamed_files.push((field_number, renamed));
        }
        let mut state = self.state();
        // `this.dvUpdatesFiles.clear()` keeps the table it had, then one `put`
        // per entry in the argument's order.
        state.dv_updates_files.clear();
        for (field_number, renamed) in renamed_files {
            state.dv_updates_files.insert(field_number, renamed);
        }
    }

    /// Returns the incremental doc-values overlay of each field, as field
    /// number to `{baseGen, deltaGenNewestFirst...}`, in Java's
    /// `HashMap<Integer, long[]>` order. Empty when every doc-values field of
    /// the segment uses the classic single-generation column.
    ///
    /// Equivalent to `SegmentCommitInfo.getDocValuesOverlays()`. Java returns
    /// its unmodifiable view of the map; the port returns a snapshot of it, as
    /// the map is shared by every holder.
    pub fn get_doc_values_overlays(&self) -> JavaIntHashMap<Vec<i64>> {
        self.state().dv_overlays.clone()
    }

    /// Returns the `{baseGen, deltaGenNewestFirst...}` overlay of a field, or
    /// `None` when it has none.
    ///
    /// Equivalent to the package-private
    /// `SegmentCommitInfo.getDocValuesOverlay(int)`; `pub` for the ported
    /// tests.
    pub fn get_doc_values_overlay(&self, field_number: i32) -> Option<Vec<i64>> {
        self.state().dv_overlays.get(field_number).cloned()
    }

    /// Records the sparse doc-values overlay generations of a field, newest
    /// delta first, over `base_gen`; an empty `delta_gens_newest_first` clears
    /// the entry.
    ///
    /// Equivalent to the package-private
    /// `SegmentCommitInfo.setDocValuesOverlay(int, long, long[])`; `pub` for
    /// the ported tests.
    pub fn set_doc_values_overlay(
        &self,
        field_number: i32,
        base_gen: i64,
        delta_gens_newest_first: &[i64],
    ) {
        let mut state = self.state();
        if delta_gens_newest_first.is_empty() {
            state.dv_overlays.remove(field_number);
            return;
        }
        let mut packed = Vec::with_capacity(delta_gens_newest_first.len() + 1);
        packed.push(base_gen);
        packed.extend_from_slice(delta_gens_newest_first);
        state.dv_overlays.insert(field_number, packed);
    }

    /// Returns whether any field of this commit carries a sparse doc-values
    /// overlay.
    ///
    /// Equivalent to `SegmentCommitInfo.hasDocValuesOverlays()`.
    pub fn has_doc_values_overlays(&self) -> bool {
        !self.state().dv_overlays.is_empty()
    }

    /// Returns the field infos update files.
    ///
    /// Java returns its unmodifiable view of the set; the port returns a
    /// snapshot of it, as the set is shared by every holder.
    pub fn get_field_infos_files(&self) -> JavaHashSet {
        self.state().field_infos_files.clone()
    }

    /// Sets the field infos update files.
    pub fn set_field_infos_files<I>(&self, files: I)
    where
        I: IntoIterator<Item = String>,
    {
        let renamed: Vec<String> = files
            .into_iter()
            .map(|f| self.info.named_for_this_segment(&f))
            .collect();
        let mut state = self.state();
        state.field_infos_files.clear();
        for f in renamed {
            state.field_infos_files.insert(f);
        }
    }

    /// Returns the buffered deletes generation.
    pub fn get_buffered_deletes_gen(&self) -> i64 {
        self.state().buffered_deletes_gen
    }

    /// Sets the buffered deletes generation.
    pub fn set_buffered_deletes_gen(&self, gen: i64) -> Result<()> {
        let mut state = self.state();
        if state.buffered_deletes_gen != -1 {
            return Err(LuceneError::illegal_state(
                "buffered deletes gen should only be set once".to_string(),
            ));
        }
        state.buffered_deletes_gen = gen;
        state.generation_advanced();
        Ok(())
    }

    /// Returns the total number of deleted documents, optionally including soft deletes.
    pub fn get_del_count_with_soft(&self, include_soft: bool) -> i32 {
        let state = self.state();
        if include_soft {
            state.del_count + state.soft_del_count
        } else {
            state.del_count
        }
    }

    /// Returns all files in use by this segment commit.
    ///
    /// Equivalent to `SegmentCommitInfo.files()`, for the callers that only
    /// test membership; [`files_ordered`](Self::files_ordered) keeps Java's
    /// iteration order.
    pub fn files(&self) -> Result<HashSet<String>> {
        Ok(self.files_ordered()?.to_std())
    }

    /// Returns all files in use by this segment commit, iteration order
    /// included.
    ///
    /// Equivalent to `SegmentCommitInfo.files()` (`SegmentCommitInfo.java:283-304`),
    /// which builds a `java.util.HashSet` with `new HashSet<>(info.files())`
    /// and then adds the live-docs files, the doc-values update files and the
    /// field-infos files, in that order.
    ///
    /// The segment's own names are shared with its
    /// [`SegmentInfo`], as Java's set shares the `String` objects; the other
    /// names are held by this set alone.
    pub fn files_ordered(&self) -> Result<JavaHashSet<IndexFileName>> {
        // PERF: `new HashSet<>(info.files())` copies the segment's set once,
        // read in place, not a clone of it, and shares its names
        // (`SegmentCommitInfo.java:285`) instead of copying each one.
        let mut files = self.info.with_files(JavaHashSet::from_set)?;

        if self.has_deletions() {
            if let Some(codec) = self.info.codec() {
                let mut live_docs_files = Vec::new();
                codec.live_docs_format().files(self, &mut live_docs_files)?;
                files.extend(live_docs_files.into_iter().map(IndexFileName::from));
            }
        }

        let (dv_updates_files, field_infos_files) = {
            let state = self.state();
            (
                state.dv_updates_files.clone(),
                state.field_infos_files.clone(),
            )
        };
        for set in dv_updates_files.values() {
            files.extend(set.iter().cloned().map(IndexFileName::from));
        }

        files.extend(field_infos_files.iter().cloned().map(IndexFileName::from));

        Ok(files)
    }

    /// Returns the total size in bytes of all files for this segment without
    /// storing the result.
    ///
    /// The value is the one [`size_in_bytes`](Self::size_in_bytes) returns.
    pub fn size_in_bytes_uncached(&self) -> Result<i64> {
        let cached = self.state().size_in_bytes;
        if cached != -1 {
            return Ok(cached);
        }
        // `for (final String fileName : files())`: Java's `HashSet` order,
        // which decides the order of the `fileLength` calls and so which
        // missing file is reported first.
        let mut sum = 0i64;
        for file in self.files_ordered()?.iter() {
            sum += self.info.directory.file_length(file)?;
        }
        Ok(sum)
    }

    /// Returns the total size in bytes of all files for this segment.
    ///
    /// Equivalent to `SegmentCommitInfo.sizeInBytes()`, which memoises the
    /// sum into the shared object.
    pub fn size_in_bytes(&self) -> Result<i64> {
        let cached = self.state().size_in_bytes;
        if cached == -1 {
            // `for (final String fileName : files())`, in Java's `HashSet`
            // order (`SegmentCommitInfo.java:270-280`).
            let mut sum = 0i64;
            for file in self.files_ordered()?.iter() {
                sum += self.info.directory.file_length(file)?;
            }
            self.state().size_in_bytes = sum;
            return Ok(sum);
        }
        Ok(cached)
    }

    /// Whether `self` and `other` are the same Java object.
    pub fn same_object(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.state, &other.state)
    }
}

impl Debug for SegmentCommitInfo {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let state = self.state();
        f.debug_struct("SegmentCommitInfo")
            .field("info", &self.info)
            .field("del_count", &state.del_count)
            .field("soft_del_count", &state.soft_del_count)
            .field("del_gen", &state.del_gen)
            .field("field_infos_gen", &state.field_infos_gen)
            .field("doc_values_gen", &state.doc_values_gen)
            .finish()
    }
}

/// Another reference to the same commit info, as a Java reference is copied;
/// Java's `clone()` is [`SegmentCommitInfo::java_clone`].
impl Clone for SegmentCommitInfo {
    fn clone(&self) -> Self {
        Self {
            info: Arc::clone(&self.info),
            state: Arc::clone(&self.state),
        }
    }
}

/// Identity, as Java's `Object.equals`.
impl PartialEq for SegmentCommitInfo {
    fn eq(&self, other: &Self) -> bool {
        self.same_object(other)
    }
}

impl Eq for SegmentCommitInfo {}

// -----------------------------------------------------------------------------
// SegmentOrder
// -----------------------------------------------------------------------------

/// Utility class to re-order segments within an `IndexReader` to assist in early
/// termination.
///
/// Equivalent to `org.apache.lucene.index.SegmentOrder`.
pub struct SegmentOrder {
    inner: Box<dyn SegmentOrderImpl>,
}

impl std::fmt::Debug for SegmentOrder {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("SegmentOrder").finish_non_exhaustive()
    }
}

impl SegmentOrder {
    /// Builds a segment order from a numeric [`Sort`], so that higher-sorting
    /// hits are more likely to be visited first and whole segments can be
    /// skipped by early termination.
    ///
    /// Equivalent to `SegmentOrder.fromSort(Sort)`. When the primary sort field
    /// is not numeric the returned order has no effect, exactly as Java's
    /// `default` branch returns an anonymous `SegmentOrder` whose `reorder`
    /// hands the reader straight back.
    pub fn from_sort(sort: &Sort) -> Self {
        let Some(primary_sort) = sort.fields().first() else {
            return Self {
                inner: Box::new(IdentitySegmentOrder),
            };
        };
        let missing_value = primary_sort.missing_value();
        let mut field_type = primary_sort.field_type();
        if let SortFieldKind::SortedNumeric { numeric_type, .. } = primary_sort.kind() {
            field_type = *numeric_type;
        }
        let field = primary_sort.field().unwrap_or_default().to_string();
        let reverse = primary_sort.reverse();

        match field_type {
            SortFieldType::Int => Self::numeric_sorter(
                field,
                match missing_value {
                    Some(MissingValue::Int(v)) => Some(i64::from(v)),
                    _ => None,
                },
                reverse,
                |b| i64::from(NumericUtils::sortable_bytes_to_int(b, 0)),
            ),
            SortFieldType::Long => Self::numeric_sorter(
                field,
                match missing_value {
                    Some(MissingValue::Long(v)) => Some(v),
                    _ => None,
                },
                reverse,
                |b| NumericUtils::sortable_bytes_to_long(b, 0),
            ),
            SortFieldType::Float => Self::numeric_sorter(
                field,
                match missing_value {
                    Some(MissingValue::Float(v)) => {
                        Some(i64::from(NumericUtils::float_to_sortable_int(v)))
                    }
                    _ => None,
                },
                reverse,
                |b| i64::from(NumericUtils::sortable_bytes_to_int(b, 0)),
            ),
            SortFieldType::Double => Self::numeric_sorter(
                field,
                match missing_value {
                    Some(MissingValue::Double(v)) => Some(NumericUtils::double_to_sortable_long(v)),
                    _ => None,
                },
                reverse,
                |b| NumericUtils::sortable_bytes_to_long(b, 0),
            ),
            _ => Self {
                inner: Box::new(IdentitySegmentOrder),
            },
        }
    }

    /// Builds the order that sorts leaves by the extreme value their skipper or
    /// point tree reports for `field`.
    ///
    /// Equivalent to the private `org.apache.lucene.index.SegmentOrder#numericSorter`,
    /// which wraps the reader's leaves in a `BaseCompositeReader` carrying a
    /// `NumericFieldReaderContextComparator`.
    fn numeric_sorter(
        field: String,
        missing_value: Option<i64>,
        reverse: bool,
        point_decoder: fn(&[u8]) -> i64,
    ) -> Self {
        Self {
            inner: Box::new(NumericSegmentOrder {
                comparator: NumericFieldReaderContextComparator {
                    field,
                    reverse,
                    missing_value,
                    point_decoder,
                },
            }),
        }
    }

    /// Produces a new view over `reader` by re-ordering the reader's segments.
    ///
    /// Equivalent to `SegmentOrder.reorder(IndexReader)`.
    ///
    /// # Errors
    ///
    /// Propagates whatever assembling the reordered composite reader raises.
    pub fn reorder(&self, reader: Arc<dyn IndexReader>) -> Result<Arc<dyn IndexReader>> {
        self.inner.reorder(reader)
    }
}

trait SegmentOrderImpl: Send + Sync {
    fn reorder(&self, reader: Arc<dyn IndexReader>) -> Result<Arc<dyn IndexReader>>;
}

/// The order Java returns for a non-numeric primary sort: the reader unchanged.
struct IdentitySegmentOrder;

impl SegmentOrderImpl for IdentitySegmentOrder {
    fn reorder(&self, reader: Arc<dyn IndexReader>) -> Result<Arc<dyn IndexReader>> {
        Ok(reader)
    }
}

/// Orders a reader's leaves by the extreme value of one numeric field.
///
/// Java returns an anonymous `BaseCompositeReader<LeafReader>` whose `doClose`
/// is a no-op and whose `getReaderCacheHelper` delegates to the wrapped reader;
/// [`MultiReader::new_reordered_view`](crate::index::MultiReader) is that
/// reader: it takes no reference on the leaves and closes nothing.
struct NumericSegmentOrder {
    comparator: NumericFieldReaderContextComparator,
}

impl SegmentOrderImpl for NumericSegmentOrder {
    fn reorder(&self, reader: Arc<dyn IndexReader>) -> Result<Arc<dyn IndexReader>> {
        let leaves = Arc::clone(&reader).leaves()?;
        let mut subs: Vec<Arc<dyn IndexReader>> = Vec::with_capacity(leaves.len());
        let mut leaf_views: Vec<Arc<dyn crate::index::LeafReader>> =
            Vec::with_capacity(leaves.len());
        for context in &leaves {
            subs.push(context.reader());
            leaf_views.push(context.leaf_reader());
        }

        // Java sorts inside `BaseCompositeReader`'s constructor with a
        // `Comparator` that memoises each leaf's sort value in a map keyed by
        // the leaf's core cache key (`getSortValue`). Loading each leaf's
        // value once, before the sort, is the same memoisation without the
        // map; the sort is stable, as Java's `Arrays.sort` of objects is.
        let values: Vec<i64> = leaf_views
            .iter()
            .map(|leaf| self.comparator.load_sort_value(leaf.as_ref()))
            .collect();
        let mut order: Vec<usize> = (0..subs.len()).collect();
        order.sort_by(|&a, &b| self.comparator.compare(values[a], values[b]));

        let sorted: Vec<Arc<dyn IndexReader>> =
            order.into_iter().map(|i| Arc::clone(&subs[i])).collect();
        Ok(Arc::new(crate::index::MultiReader::new_reordered_view(
            sorted, reader,
        )?))
    }
}

/// Orders leaves by the smallest (or, reversed, the largest) value of one
/// numeric field.
///
/// Equivalent to the private
/// `org.apache.lucene.index.SegmentOrder.NumericFieldReaderContextComparator`.
struct NumericFieldReaderContextComparator {
    field: String,
    reverse: bool,
    missing_value: Option<i64>,
    point_decoder: fn(&[u8]) -> i64,
}

impl NumericFieldReaderContextComparator {
    /// Orders two leaves by their sort values, `v1` and `v2`, which the
    /// caller loaded once per leaf (Java's memoising `getSortValue`).
    ///
    /// Equivalent to `NumericFieldReaderContextComparator.compare(LeafReader, LeafReader)`:
    /// `reverse ? Long.compare(v2, v1) : Long.compare(v1, v2)`.
    fn compare(&self, v1: i64, v2: i64) -> std::cmp::Ordering {
        if self.reverse {
            v2.cmp(&v1)
        } else {
            v1.cmp(&v2)
        }
    }

    /// Reads the extreme value of `field` in `reader` from the doc-values
    /// skipper, or from the point tree when there is no skipper.
    ///
    /// Equivalent to `NumericFieldReaderContextComparator.loadSortValue(LeafReader)`.
    /// Java cannot rethrow from inside a `Comparator`, so it answers as if the
    /// index structures were absent when reading them fails; this port does the
    /// same rather than failing the whole reorder.
    fn load_sort_value(&self, reader: &dyn crate::index::LeafReader) -> i64 {
        match self.load_sort_value_inner(reader) {
            Ok(Some(value)) => value,
            Ok(None) | Err(_) => {
                if self.reverse {
                    i64::MAX
                } else {
                    i64::MIN
                }
            }
        }
    }

    fn load_sort_value_inner(&self, reader: &dyn crate::index::LeafReader) -> Result<Option<i64>> {
        if let Some(skipper) = reader.get_doc_values_skipper(&self.field)? {
            if skipper.global_doc_count() == reader.max_doc() || self.missing_value.is_none() {
                return Ok(Some(if self.reverse {
                    skipper.global_max_value()
                } else {
                    skipper.global_min_value()
                }));
            }
            let missing = self.missing_value.unwrap_or_default();
            return Ok(Some(if self.reverse {
                skipper.global_max_value().max(missing)
            } else {
                skipper.global_min_value().min(missing)
            }));
        }
        if let Some(point_values) = reader.get_point_values(&self.field)? {
            let packed = if self.reverse {
                point_values.max_packed_value()?
            } else {
                point_values.min_packed_value()?
            };
            let Some(packed) = packed else {
                return Ok(None);
            };
            let decoded = (self.point_decoder)(&packed);
            if point_values.doc_count()? == reader.max_doc() || self.missing_value.is_none() {
                return Ok(Some(decoded));
            }
            let missing = self.missing_value.unwrap_or_default();
            return Ok(Some(if self.reverse {
                decoded.max(missing)
            } else {
                decoded.min(missing)
            }));
        }
        Ok(None)
    }
}

// -----------------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codecs::state::{SegmentReadState, SegmentWriteState};
    use crate::codecs::tests::DummyCodec;
    use crate::codecs::FilterCodec;
    use crate::index::FieldInfos;
    use crate::store::{ByteBuffersDirectory, DefaultIOContext, Directory};
    use crate::util::Version;
    use std::sync::Arc;

    fn test_codec() -> Arc<dyn Codec> {
        Arc::new(FilterCodec::new(
            "TestCodec",
            Arc::new(DummyCodec::new("Dummy")),
        ))
    }

    /// `setDocValuesOverlay` records, replaces and, with an empty delta list,
    /// clears a field's entry; `clone()` copies the map
    /// (`SegmentCommitInfo.java:157-178, 444-446`, 10.6.1).
    #[test]
    fn doc_values_overlays_are_set_replaced_cleared_and_cloned() {
        let sci = SegmentCommitInfo::new(
            test_segment_info("_0", 10),
            0,
            0,
            -1,
            -1,
            -1,
            StringHelper::random_id(),
        )
        .unwrap();
        assert!(!sci.has_doc_values_overlays());
        assert!(sci.get_doc_values_overlays().is_empty());
        assert_eq!(sci.get_doc_values_overlay(3), None);

        sci.set_doc_values_overlay(3, -1, &[1]);
        sci.set_doc_values_overlay(7, 2, &[5, 4]);
        assert!(sci.has_doc_values_overlays());
        assert_eq!(sci.get_doc_values_overlay(3), Some(vec![-1, 1]));
        assert_eq!(sci.get_doc_values_overlay(7), Some(vec![2, 5, 4]));

        sci.set_doc_values_overlay(3, -1, &[6, 1]);
        assert_eq!(sci.get_doc_values_overlay(3), Some(vec![-1, 6, 1]));

        let copy = sci.java_clone();
        sci.set_doc_values_overlay(3, -1, &[]);
        copy.set_doc_values_overlay(7, 8, &[9]);
        assert_eq!(sci.get_doc_values_overlay(3), None);
        assert_eq!(sci.get_doc_values_overlay(7), Some(vec![2, 5, 4]));
        assert_eq!(copy.get_doc_values_overlay(3), Some(vec![-1, 6, 1]));
        assert_eq!(copy.get_doc_values_overlay(7), Some(vec![8, 9]));

        sci.set_doc_values_overlay(7, 0, &[]);
        assert!(!sci.has_doc_values_overlays());
        assert!(sci.get_doc_values_overlays().is_empty());
        assert!(copy.has_doc_values_overlays());
    }

    fn test_segment_info(name: &str, max_doc: i32) -> SegmentInfo {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        SegmentInfo::new(
            dir,
            Version::LUCENE_10_5_0,
            Some(Version::LUCENE_10_5_0),
            name.to_string(),
            max_doc,
            false,
            false,
            test_codec(),
            HashMap::from([("source".to_string(), "flush".to_string())]),
            StringHelper::random_id(),
            HashMap::from([("test".to_string(), "value".to_string())]),
            None,
        )
        .unwrap()
    }

    /// Regression test: `DocumentsWriterPerThread` builds its `SegmentInfo`
    /// before the document count is known and passes `UNSET_MAX_DOC`, exactly
    /// as `DocumentsWriterPerThread`'s Java constructor passes `-1`. Rejecting
    /// that value made the whole indexing pipeline impossible to construct.
    #[test]
    fn segment_info_accepts_an_unset_max_doc_and_any_other_value() {
        let mut info = test_segment_info("_0", UNSET_MAX_DOC);
        assert!(
            info.max_doc().is_err(),
            "maxDoc must stay unreadable until it is set"
        );
        info.set_max_doc(7).unwrap();
        assert_eq!(info.max_doc().unwrap(), 7);
        assert!(info.set_max_doc(8).is_err(), "maxDoc may only be set once");

        // `SegmentInfo`'s constructor stores `maxDoc` as given
        // (`SegmentInfo.java:115-144`): only `-1` is the "unset" value
        // `maxDoc()` refuses.
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let info = SegmentInfo::new(
            dir,
            Version::LUCENE_10_5_0,
            Some(Version::LUCENE_10_5_0),
            "_1".to_string(),
            -2,
            false,
            false,
            test_codec(),
            HashMap::new(),
            StringHelper::random_id(),
            HashMap::new(),
            None,
        )
        .unwrap();
        assert_eq!(info.max_doc().unwrap(), -2);
    }

    /// Regression test: the clone of an info whose files are not set used to
    /// report an empty set. `files()` must refuse to answer, as for the
    /// original (`SegmentInfo.java:205-212`).
    #[test]
    fn a_clone_has_the_files_of_its_original() {
        let info = test_segment_info("_0", 42);
        let before = info.clone();
        for unset in [&info, &before] {
            let error = unset.files().unwrap_err();
            assert!(matches!(
                error.kind(),
                crate::error::LuceneErrorKind::IllegalState { message, .. }
                    if message == "files were not computed yet; segment=_0 maxDoc=42"
            ));
        }

        info.set_files(["_0.fdt".to_string(), "_0.fdx".to_string()])
            .unwrap();
        let after = info.clone();
        assert_eq!(after.files().unwrap(), info.files().unwrap());
        assert_eq!(after.files().unwrap().len(), 2);
        assert!(before.files().is_err(), "the clone has a set of its own");
    }

    #[test]
    fn segment_info_basic() {
        let info = test_segment_info("_0", 42);
        assert_eq!(info.name, "_0");
        assert_eq!(info.max_doc().unwrap(), 42);
        assert_eq!(info.version(), Version::LUCENE_10_5_0);
        assert!(!info.get_use_compound_file());
        assert!(!info.get_has_blocks());
        assert_eq!(info.get_attribute("test").unwrap(), "value");
        assert_eq!(info.get_diagnostics().get("source").unwrap(), "flush");
    }

    /// `setFiles` replaces the set, then validates and renames every name
    /// through `addFiles` (`SegmentInfo.java:309-345`): a foreign segment's
    /// file is renamed for this segment, a name that is not a codec file name
    /// or ends in `.tmp` is refused with Java's message, and a refusal leaves
    /// the new, empty set behind.
    /// `public final SegmentInfo info` (`SegmentCommitInfo.java:38`): a copied
    /// reference and Java's `clone()` (`SegmentCommitInfo.java:427-430`) both
    /// hold the one `SegmentInfo`, so `setFiles` through one is seen through
    /// every other.
    #[test]
    fn commit_info_clones_share_their_segment_info() {
        let commit = SegmentCommitInfo::new(
            test_segment_info("_0", 10),
            0,
            0,
            -1,
            -1,
            -1,
            StringHelper::random_id(),
        )
        .unwrap();
        let reference = commit.clone();
        let java_clone = commit.java_clone();
        assert!(Arc::ptr_eq(&commit.info, &reference.info));
        assert!(Arc::ptr_eq(&commit.info, &java_clone.info));
        assert!(!java_clone.same_object(&commit));

        java_clone.info.set_files(["_0.fdt".to_string()]).unwrap();
        assert!(commit.info.files().unwrap().contains("_0.fdt"));
        assert!(reference.info.files().unwrap().contains("_0.fdt"));
    }

    #[test]
    fn set_files_validates_and_renames_as_java() {
        let info = test_segment_info("_0", 10);
        info.set_files(["_7.fdt".to_string(), "_0_Lucene104_0.doc".to_string()])
            .unwrap();
        let files = info.files().unwrap();
        assert!(
            files.contains("_0.fdt"),
            "namedForThisSegment renames `_7.fdt`"
        );
        assert!(files.contains("_0_Lucene104_0.doc"));
        assert_eq!(files.len(), 2);

        let error = info
            .set_files(["_0.fnm".to_string(), "foo.bar".to_string()])
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            LuceneError::illegal_argument(
                "invalid codec filename 'foo.bar', must match: _[a-z0-9]+(_.*)?\\..*".to_string()
            )
            .to_string()
        );
        assert!(
            info.files().unwrap().is_empty(),
            "Java has already replaced the set when addFiles throws"
        );

        let error = info.set_files(["_0.TMP".to_string()]).unwrap_err();
        assert_eq!(
            error.to_string(),
            LuceneError::illegal_argument(
                "invalid codec filename '_0.TMP', cannot end with .tmp extension".to_string()
            )
            .to_string()
        );
    }

    /// `SegmentCommitInfo.files()` starts from `new HashSet<>(info.files())`
    /// (`SegmentCommitInfo.java:285`), which copies references: every segment
    /// name in the commit set is the segment set's own allocation, renamed
    /// names included, and the set iterates as the same `String` set would.
    /// Positive control: [`SegmentInfo::files_ordered`] still returns copies.
    #[test]
    fn commit_files_share_the_segment_names_in_java_hash_set_order() {
        let names: Vec<String> = [
            "_0.fdt",
            "_0.fdx",
            "_0.fdm",
            "_0.fnm",
            "_0.si",
            "_0_Lucene104_0.doc",
            "_0_Lucene104_0.tim",
            "_7.nvd",
        ]
        .iter()
        .map(|name| name.to_string())
        .collect();
        let info = test_segment_info("_0", 10);
        info.set_files(names.clone()).unwrap();
        let commit =
            SegmentCommitInfo::new(info, 0, 0, -1, -1, -1, StringHelper::random_id()).unwrap();

        let files = commit.files_ordered().unwrap();
        let renamed: JavaHashSet = names
            .iter()
            .map(|name| commit.info.named_for_this_segment(name))
            .collect();
        let expected = JavaHashSet::from_set(&renamed);
        assert_eq!(files.table_length(), expected.table_length());
        assert_eq!(
            files.iter().map(IndexFileName::as_str).collect::<Vec<_>>(),
            expected.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert!(files.contains("_0.nvd"), "`_7.nvd` renamed");

        let same_allocation = |name: &str| {
            commit
                .info
                .with_files(|own| own.iter().any(|held| std::ptr::eq(held.as_str(), name)))
                .unwrap()
        };
        assert!(files.iter().all(|name| same_allocation(name.as_str())));
        let copies = commit.info.files_ordered().unwrap();
        assert_eq!(copies.len(), files.len());
        assert!(copies.iter().all(|name| !same_allocation(name)));
    }

    #[test]
    fn segment_info_files_round_trip() {
        let info = test_segment_info("_0", 10);
        let mut files = HashSet::new();
        files.insert("_0.fnm".to_string());
        files.insert("_0.si".to_string());
        info.set_files(files).unwrap();
        assert_eq!(info.files().unwrap().len(), 2);

        info.add_file("_0.doc".to_string()).unwrap();
        let set = info.files().unwrap();
        assert!(set.contains("_0.doc"));
        assert!(set.contains("_0.fnm"));
        assert!(set.contains("_0.si"));
    }

    #[test]
    fn segment_info_named_for_this_segment() {
        let info = test_segment_info("_a", 5);
        assert_eq!(info.named_for_this_segment("_0.fnm"), "_a.fnm");
        assert_eq!(info.named_for_this_segment("fnm"), "_afnm");
        // The doc-values update files of generation 1 keep their generation and
        // codec suffix, as `IndexFileNames.stripSegmentName` keeps everything
        // from the second `'_'` on.
        assert_eq!(
            info.named_for_this_segment("_0_1_Lucene90_0.dvd"),
            "_a_1_Lucene90_0.dvd"
        );
        assert_eq!(info.named_for_this_segment("_0_1.fnm"), "_a_1.fnm");
        assert_eq!(
            info.named_for_this_segment("_0_Lucene104_0.doc"),
            "_a_Lucene104_0.doc"
        );
    }

    #[test]
    fn segment_info_max_doc_validation() {
        // `-1` is Lucene's "not set yet" sentinel, which `maxDoc()` refuses;
        // the constructor validates nothing (`SegmentInfo.java:115-144`).
        let info = test_segment_info("_0", UNSET_MAX_DOC);
        assert!(info.max_doc().is_err());

        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let result = SegmentInfo::new(
            dir,
            Version::LUCENE_10_5_0,
            Some(Version::LUCENE_10_5_0),
            "_0".to_string(),
            -3,
            false,
            false,
            test_codec(),
            HashMap::new(),
            StringHelper::random_id(),
            HashMap::new(),
            None,
        );
        assert_eq!(result.unwrap().max_doc().unwrap(), -3);
    }

    #[test]
    fn segment_commit_info_basic() {
        let info = test_segment_info("_0", 100);
        let sci = SegmentCommitInfo::new(info, 5, 3, 0, -1, -1, StringHelper::random_id()).unwrap();
        assert_eq!(sci.get_del_count(), 5);
        assert_eq!(sci.get_soft_del_count(), 3);
        assert!(sci.has_deletions());
        assert!(!sci.has_field_updates());
        assert_eq!(sci.get_del_gen(), 0);
        assert_eq!(sci.get_next_write_del_gen(), 1);

        sci.advance_del_gen();
        assert_eq!(sci.get_del_gen(), 1);
        assert_eq!(sci.get_next_write_del_gen(), 2);
    }

    #[test]
    fn segment_commit_info_clone_preserves_id() {
        let info = test_segment_info("_0", 10);
        let sci =
            SegmentCommitInfo::new(info, 0, 0, -1, -1, -1, StringHelper::random_id()).unwrap();
        let cloned = sci.clone();
        assert_eq!(sci.get_del_count(), cloned.get_del_count());
        // Java's SegmentCommitInfo.clone() preserves the id.
        assert_eq!(sci.id(), cloned.id());
    }

    #[test]
    fn segment_commit_info_del_count_validation() {
        let info = test_segment_info("_0", 11);
        let sci =
            SegmentCommitInfo::new(info, 0, 0, -1, -1, -1, StringHelper::random_id()).unwrap();
        assert!(sci.set_del_count(12).is_err());
        assert!(sci.set_soft_del_count(12).is_err());
        assert!(sci.set_del_count(6).is_ok());
        assert!(sci.set_soft_del_count(5).is_ok());
        // `assert softDelCount + delCount <= info.maxDoc()`
        // (`SegmentCommitInfo.java:389-390`): an assertion, raised only
        // under `-ea`, this port's `debug_assertions`.
        let over =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sci.set_soft_del_count(6)));
        if cfg!(debug_assertions) {
            assert!(over.is_err());
        } else {
            assert!(over.unwrap().is_ok());
        }
    }

    #[test]
    fn segment_read_state_new() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let info = test_segment_info("_0", 10);
        let field_infos = FieldInfos::default();
        let ctx: &dyn crate::store::IOContext = &DefaultIOContext::default();
        let state = SegmentReadState::new(dir, &info, &field_infos, ctx);
        assert!(state.segment_suffix.is_empty());
        assert_eq!(state.segment_info.name, "_0");

        let state2 = state.with_new_suffix("_1".to_string());
        assert_eq!(state2.segment_suffix, "_1");
        assert_eq!(state2.segment_info.name, "_0");
    }

    #[test]
    fn segment_write_state_new() {
        let info_stream: &dyn crate::util::InfoStream = &crate::util::NoOutputInfoStream;
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let info = test_segment_info("_0", 10);
        let field_infos = FieldInfos::default();
        let seg_updates = crate::codecs::stub::BufferedUpdates::default();
        let ctx: &dyn crate::store::IOContext = &DefaultIOContext::default();
        let mut state =
            SegmentWriteState::new(info_stream, dir, &info, &field_infos, &seg_updates, ctx);
        assert!(state.segment_suffix.is_empty());
        assert_eq!(state.del_count_on_flush, 0);

        state.live_docs = Some(crate::util::FixedBitSet::new(10));
        let state2 = state.with_new_suffix("_2".to_string());
        assert_eq!(state2.segment_suffix, "_2");
        assert!(state2.live_docs.is_some());
    }

    #[test]
    fn segment_info_to_string_with_del_count() {
        let info = test_segment_info("_a", 45);
        let s = info.to_string_with_del_count(4);
        assert!(s.starts_with("_a("));
        assert!(s.contains("):C45/4"));
    }
}

impl SegmentCommitInfo {
    /// Port of `SegmentCommitInfo.toString(int pendingDelCount)`, which is
    /// `info.toString(delCount + pendingDelCount)`.
    ///
    /// Unlike [`Display`], this *does* fold in this commit's
    /// own deletion count.
    pub fn to_string_with_pending_del_count(&self, pending_del_count: i32) -> String {
        self.info
            .to_string_with_del_count(self.get_del_count() + pending_del_count)
    }

    /// Returns the long-form description the info stream logs for this commit.
    ///
    /// Equivalent to `SegmentCommitInfo.toStringVerbose()`, which appends the
    /// segment id and whichever of the three generations and the soft-delete
    /// count are set to [`SegmentInfo::to_string_verbose`].
    ///
    /// **Divergence from Lucene 10.6.1.** Java guards the id with
    /// `this.id != null`. This port's [`id`](Self::id) is a `[u8; ID_LENGTH]`
    /// and is always present — every format the crate reads carries one — so
    /// the guard has no counterpart and the clause is always emitted.
    pub fn to_string_verbose(&self) -> String {
        let mut s = self.info.to_string_verbose();
        let state = self.state();
        s.push_str(" :id=");
        s.push_str(&StringHelper::id_to_string(Some(&state.id)));
        if state.del_gen != -1 {
            s.push_str(&format!(":delGen={}", state.del_gen));
        }
        if state.field_infos_gen != -1 {
            s.push_str(&format!(":fieldInfosGen={}", state.field_infos_gen));
        }
        if state.doc_values_gen != -1 {
            s.push_str(&format!(":dvGen={}", state.doc_values_gen));
        }
        if state.soft_del_count > 0 {
            s.push_str(&format!(" :softDel={}", state.soft_del_count));
        }
        s
    }
}

impl Display for SegmentCommitInfo {
    /// Port of `SegmentCommitInfo.toString()`, which is `info.toString()` — so
    /// the deletion count is **not** included, unlike
    /// [`SegmentCommitInfo::to_string_with_pending_del_count`], which is the
    /// overload `SegmentInfos.toString()` calls with zero.
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.info.to_string_with_del_count(0))
    }
}

#[cfg(test)]
mod census_gap_index_sort_tests {
    use crate::codecs::{register_codec, Lucene104Codec};
    use crate::document::{Document, Store, StringField};
    use crate::index::index_writer::IndexWriter;
    use crate::index::index_writer_config::IndexWriterConfig;
    use crate::index::SegmentInfos;
    use crate::search::{Sort, SortField, SortFieldType};
    use crate::store::{ByteBuffersDirectory, Directory};
    use std::sync::Arc;

    /// G-027: an unsorted segment has `getIndexSort() == null` once written
    /// and read back, so `IndexWriter.validateIndexSort` prints
    /// `indexSort=null` (`IndexWriter.java:1224-1234`).
    #[test]
    fn gap_g027_unsorted_segment_has_no_index_sort() {
        let _ = register_codec("Lucene104", Lucene104Codec::new());
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
        let writer = IndexWriter::new(Arc::clone(&dir), IndexWriterConfig::new()).unwrap();
        let mut doc = Document::new();
        doc.add(StringField::new("id", "a".to_string(), Store::NO).unwrap());
        writer.add_document(&doc).unwrap();
        writer.commit().unwrap();
        writer.close().unwrap();

        let infos = SegmentInfos::read_latest_commit(Arc::clone(&dir)).unwrap();
        let info = infos.info(0);
        assert!(info.info.index_sort().is_none());

        let config = IndexWriterConfig::new();
        config
            .set_index_sort(
                Sort::new_fields(vec![SortField::new(
                    Some("foo".to_string()),
                    SortFieldType::Long,
                )
                .unwrap()])
                .unwrap(),
            )
            .unwrap();
        let error = match IndexWriter::new(Arc::clone(&dir), config) {
            Ok(_) => panic!("an index sort over an unsorted segment must be refused"),
            Err(e) => e,
        };
        let text = error.to_string();
        assert!(
            text.contains("cannot change previous indexSort=null (from segment=_0("),
            "{text}"
        );
        assert!(text.ends_with("to new indexSort=<long: \"foo\">"), "{text}");
    }
}

#[cfg(test)]
mod numeric_field_reader_context_comparator_tests {
    use super::*;
    use std::cmp::Ordering;

    fn comparator(reverse: bool) -> NumericFieldReaderContextComparator {
        NumericFieldReaderContextComparator {
            field: "f".to_string(),
            reverse,
            missing_value: None,
            point_decoder: |_| 0,
        }
    }

    /// #594: `NumericFieldReaderContextComparator.compare` is
    /// `reverse ? Long.compare(v2, v1) : Long.compare(v1, v2)`
    /// (`SegmentOrder.java`). The former negated sort key
    /// (`value.saturating_neg()`) tied `i64::MIN` and `i64::MIN + 1` in a
    /// reversed sort; `Long.compare` puts the larger one first.
    #[test]
    fn reverse_compare_orders_min_and_min_plus_one_like_long_compare() {
        let reversed = comparator(true);
        assert_eq!(reversed.compare(i64::MIN + 1, i64::MIN), Ordering::Less);
        assert_eq!(reversed.compare(i64::MIN, i64::MIN + 1), Ordering::Greater);
        assert_eq!(reversed.compare(i64::MAX, i64::MAX), Ordering::Equal);
        let forward = comparator(false);
        assert_eq!(forward.compare(i64::MIN, i64::MIN + 1), Ordering::Less);
        assert_eq!(forward.compare(5, -5), Ordering::Greater);

        // A stable reversed sort of the leaf values, as `Arrays.sort` does.
        let values = [i64::MIN, i64::MIN + 1, 3, i64::MIN];
        let mut order: Vec<usize> = (0..values.len()).collect();
        order.sort_by(|&a, &b| reversed.compare(values[a], values[b]));
        assert_eq!(order, vec![2, 1, 0, 3]);
    }
}
