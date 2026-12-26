//! Lucene 9.0 compound-file format.
//!
//! Ports `Lucene90CompoundFormat` and `Lucene90CompoundReader` from Apache
//! Lucene Core 10.6.1.

#![deny(unsafe_code)]

use crate::util::{IOUtils, PriorityQueue, PriorityQueueComparator};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::codecs::codec_util;
use crate::codecs::compound::CompoundFormat;
use crate::codecs::compound::{CompoundDirectory, CompoundFileEntry};
use crate::codecs::stub::SegmentInfo;
use crate::error::{LuceneError, LuceneErrorKind, Result};
use crate::index::index_file_names::{
    segment_file_name, strip_segment_name, COMPOUND_FILE_ENTRIES_EXTENSION, COMPOUND_FILE_EXTENSION,
};
use crate::store::{Directory, IOContext, IndexInput, IndexOutput, Lock, DEFAULT_IO_CONTEXT};

const DATA_CODEC: &str = "Lucene90CompoundData";
/// Codec name of the entries (`.cfe`) file.
///
/// Equivalent to the package-private `Lucene90CompoundFormat.ENTRY_CODEC`;
/// `pub` here, as tests outside the crate read it the way Java's
/// same-package tests do.
pub const ENTRY_CODEC: &str = "Lucene90CompoundEntries";
/// First version of the compound format.
///
/// Equivalent to the package-private `Lucene90CompoundFormat.VERSION_START`;
/// `pub` for the same reason.
pub const VERSION_START: i32 = 0;
/// Current version of the compound format.
///
/// Equivalent to the package-private `Lucene90CompoundFormat.VERSION_CURRENT`;
/// `pub` for the same reason.
pub const VERSION_CURRENT: i32 = VERSION_START;

/// Alignment applied to each embedded file's start offset.
///
/// Matches `Lucene90CompoundFormat.ALIGNMENT_BYTES`.
const ALIGNMENT_BYTES: i32 = 64;

/// Lucene 9.0 compound-file format.
///
/// Equivalent to `org.apache.lucene.codecs.lucene90.Lucene90CompoundFormat`.
#[derive(Debug, Default, Clone, Copy)]
pub struct Lucene90CompoundFormat;

impl Lucene90CompoundFormat {
    /// Creates a new compound-file format instance.
    pub fn new() -> Self {
        Self
    }
}

impl CompoundFormat for Lucene90CompoundFormat {
    fn name(&self) -> &str {
        "Lucene90CompoundFormat"
    }

    fn get_compound_reader(
        &self,
        dir: &Arc<dyn Directory>,
        segment_info: &SegmentInfo,
    ) -> Result<Box<dyn CompoundDirectory>> {
        let reader = Lucene90CompoundReader::new(dir, segment_info)?;
        Ok(Box::new(reader))
    }

    fn write(
        &self,
        dir: &dyn Directory,
        segment_info: &SegmentInfo,
        context: &dyn IOContext,
    ) -> Result<()> {
        let data_file = segment_file_name(&segment_info.name, "", COMPOUND_FILE_EXTENSION);
        let entries_file =
            segment_file_name(&segment_info.name, "", COMPOUND_FILE_ENTRIES_EXTENSION);

        // `try (IndexOutput data = dir.createOutput(dataFile, context);
        //      IndexOutput entries = dir.createOutput(entriesFile, context))`
        // (`Lucene90CompoundFormat.java:97-106`): both outputs are closed on
        // every exit, `entries` first; an exception of the body (or of
        // creating `entries`) wins over those of the closes, which Java
        // suppresses, and the first failing close wins over the second.
        let mut data = dir.create_output(&data_file, context)?;
        IOUtils::try_with_resource(
            data.as_mut(),
            |data| {
                let mut entries = dir.create_output(&entries_file, context)?;
                IOUtils::try_with_resource(
                    entries.as_mut(),
                    |entries| {
                        codec_util::write_index_header(
                            data,
                            DATA_CODEC,
                            VERSION_CURRENT,
                            &segment_info.id(),
                            "",
                        )?;
                        codec_util::write_index_header(
                            entries,
                            ENTRY_CODEC,
                            VERSION_CURRENT,
                            &segment_info.id(),
                            "",
                        )?;

                        write_compound_file(entries, data, dir, segment_info)?;

                        codec_util::write_footer(data)?;
                        codec_util::write_footer(entries)
                    },
                    |entries| entries.close(),
                )
            },
            |data| data.close(),
        )
    }
}

/// A file to pack, with its length.
///
/// Equivalent to `Lucene90CompoundFormat.SizedFile`.
struct SizedFile {
    name: String,
    length: i64,
}

/// Orders files by ascending length, so that small files are more likely to
/// fit into one page.
///
/// Equivalent to `Lucene90CompoundFormat.SizedFileQueue`, a Lucene
/// `PriorityQueue` whose `lessThan` compares the lengths
/// (`Lucene90CompoundFormat.java:111-120`).
struct SizedFileQueue;

impl PriorityQueueComparator<SizedFile> for SizedFileQueue {
    fn less_than(&self, sf1: &SizedFile, sf2: &SizedFile) -> bool {
        sf1.length < sf2.length
    }
}

/// Equivalent to `Lucene90CompoundFormat.writeCompoundFile`
/// (`Lucene90CompoundFormat.java:122-166`): the files are queued in the
/// iteration order of the segment's file set and popped by ascending length,
/// each copied at a 64-byte aligned offset.
fn write_compound_file(
    entries: &mut dyn IndexOutput,
    data: &mut dyn IndexOutput,
    dir: &dyn Directory,
    segment_info: &SegmentInfo,
) -> Result<()> {
    let files = segment_info.files_ordered()?;
    let num_files = files.len();
    entries.write_v_int(num_files as i32)?;
    // first put files in ascending size order so small files fit more likely into one page
    let mut pq = PriorityQueue::new(num_files, SizedFileQueue)?;
    for filename in files.iter() {
        let length = dir.file_length(filename)?;
        pq.add(SizedFile {
            name: filename.clone(),
            length,
        });
    }
    while let Some(sized_file) = pq.pop() {
        let file = sized_file.name;
        // align file start offset
        let start_offset = data.align_file_pointer(ALIGNMENT_BYTES)?;
        // write bytes for file
        // `try (ChecksumIndexInput in = dir.openChecksumInput(file))`
        // (`Lucene90CompoundFormat.java:122-138`): closed on every exit.
        let mut input = dir.open_checksum_input(&file)?;
        IOUtils::try_with_resource(
            &mut input,
            |input| {
                // just copies the index header, verifying that its id matches what we expect
                codec_util::verify_and_copy_index_header(input.as_mut(), data, &segment_info.id())?;

                // copy all bytes except the footer
                let num_bytes_to_copy =
                    input.length() - codec_util::footer_length() as i64 - input.file_pointer()?;
                data.copy_bytes(input.as_mut(), num_bytes_to_copy)?;

                // verify footer (checksum) matches for the incoming file we are copying
                let checksum = codec_util::check_footer(input.as_mut())?;

                // this is poached from CodecUtil.writeFooter, but we need to use our own
                // checksum, not data.getChecksum()
                codec_util::write_be_int(data, codec_util::FOOTER_MAGIC)?;
                codec_util::write_be_int(data, 0)?;
                codec_util::write_be_long(data, checksum)?;
                Ok(())
            },
            |input| input.close(),
        )?;

        let end_offset = data.file_pointer();
        let length = end_offset - start_offset;

        // write entry for file
        entries.write_string(strip_segment_name(&file))?;
        entries.write_long(start_offset)?;
        entries.write_long(length)?;
    }
    Ok(())
}

/// Read-only directory view over a Lucene 9.0 compound file.
///
/// Equivalent to `org.apache.lucene.codecs.lucene90.Lucene90CompoundReader`:
/// the `.cfs` is opened as `handle` and every sub-file is a slice of it. It is
/// opened again, and that copy kept until the reader closes, when a sub-file
/// already opened with one access pattern is opened with one that conflicts
/// with it.
pub struct Lucene90CompoundReader {
    /// The directory the compound file was opened from, as Java's `final
    /// Directory directory`: opens the further copies of the data file, and
    /// is rendered by `toString()`.
    directory: Arc<dyn Directory>,
    segment_name: String,
    data_file_name: String,
    entries: CompoundEntries,
    /// The input the constructor opened, which is also the first copy.
    handle: SharedData,
    /// Java's `copies` and `closed`, which it guards by the reader's monitor.
    copies: Mutex<Copies>,
}

/// An open input over the data file.
///
/// Shared because Java's `handle` is also the data of the first `Copy`; behind
/// a mutex because `close()` closes it through the shared reader. Where both
/// locks are needed, `Lucene90CompoundReader::copies` is taken first.
type SharedData = Arc<Mutex<Box<dyn IndexInput>>>;

/// Locks an input over the data file.
fn lock_data(data: &SharedData) -> MutexGuard<'_, Box<dyn IndexInput>> {
    data.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A copy of the data file and the context each inner file was first opened
/// with on it.
///
/// Equivalent to the record `Lucene90CompoundReader.Copy`.
struct Copy {
    data: SharedData,
    contexts: HashMap<String, Box<dyn IOContext>>,
}

/// The state Java guards by the reader's monitor.
struct Copies {
    /// The copies of the data file, starting with `handle`; empty once closed.
    copies: Vec<Copy>,
    closed: bool,
}

/// An owned copy of `context`, which the caller only lends.
fn owned_context(context: &dyn IOContext) -> Box<dyn IOContext> {
    context.with_hints(context.hints())
}

impl std::fmt::Debug for Lucene90CompoundReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lucene90CompoundReader")
            .field("segment_name", &self.segment_name)
            .field("handle", &self.handle().resource_description())
            .finish_non_exhaustive()
    }
}

impl Lucene90CompoundReader {
    /// The `.cfs` handle every sub-file is sliced from.
    fn handle(&self) -> MutexGuard<'_, Box<dyn IndexInput>> {
        lock_data(&self.handle)
    }

    /// Opens the compound reader for the given segment.
    ///
    /// Equivalent to `Lucene90CompoundReader(Directory, SegmentInfo)`
    /// (`Lucene90CompoundReader.java:69-113`).
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::CorruptIndex`] when the entries file or the data
    /// file's header or footer structure is invalid, or when the data file's
    /// length is not the one the entries imply; propagates any I/O error.
    pub fn new(directory: &Arc<dyn Directory>, segment_info: &SegmentInfo) -> Result<Self> {
        // PERF: the directory is rendered by `toString()` only, as Java does.
        let dir: &dyn Directory = directory.as_ref();
        let segment_name = segment_info.name.clone();
        let data_file_name = segment_file_name(&segment_name, "", COMPOUND_FILE_EXTENSION);
        let entries_file = segment_file_name(&segment_name, "", COMPOUND_FILE_ENTRIES_EXTENSION);

        let (version, entries) = read_entries(&segment_info.id(), dir, &entries_file)?;

        // find the last FileEntry in the map (largest offset+length) and add length of codec footer:
        let expected_length = entries
            .mapping
            .values()
            .map(|e| e.entry.offset + e.entry.length)
            .max()
            .unwrap_or_else(|| codec_util::index_header_length(DATA_CODEC, "") as i64)
            + codec_util::footer_length() as i64;

        let mut handle = dir.open_input(&data_file_name, &*DEFAULT_IO_CONTEXT)?;
        // `IOUtils.closeWhileHandlingException(handle)` when a check fails
        // (`Lucene90CompoundReader.java:109-113`).
        IOUtils::try_or_close(
            &mut handle,
            |handle| {
                codec_util::check_index_header(
                    handle.as_mut(),
                    DATA_CODEC,
                    version,
                    version,
                    &segment_info.id(),
                    "",
                )?;

                // NOTE: data file is too costly to verify checksum against all the bytes on open,
                // but for now we at least verify proper structure of the checksum footer: which looks
                // for FOOTER_MAGIC + algorithmID. This is cheap and can detect some forms of corruption
                // such as file truncation.
                codec_util::retrieve_checksum(handle.as_mut())?;

                // We also validate length, because e.g. if you strip 16 bytes off the .cfs we otherwise
                // would not detect it:
                if handle.length() != expected_length {
                    // `Lucene90CompoundReader.java:102-107`.
                    return Err(LuceneError::corrupt_index(
                        format!(
                            "length should be {expected_length} bytes, but is {} instead",
                            handle.length()
                        ),
                        handle.to_java_string(),
                    ));
                }
                Ok(())
            },
            |handle| handle.close(),
        )?;

        let handle: SharedData = Arc::new(Mutex::new(handle));
        Ok(Self {
            directory: Arc::clone(directory),
            segment_name,
            data_file_name,
            entries,
            copies: Mutex::new(Copies {
                copies: vec![Copy {
                    data: Arc::clone(&handle),
                    contexts: HashMap::new(),
                }],
                closed: false,
            }),
            handle,
        })
    }
}

/// Reads the entries file, returning its format version and the mapping.
///
/// Equivalent to `Lucene90CompoundReader.readEntries`
/// (`Lucene90CompoundReader.java:116-141`), whose `checkFooter(entriesStream,
/// priorE)` also runs when reading the mapping failed.
fn read_entries(
    segment_id: &[u8],
    dir: &dyn Directory,
    entries_file: &str,
) -> Result<(i32, CompoundEntries)> {
    let mut entries_stream = dir.open_checksum_input(entries_file)?;
    // `try (ChecksumIndexInput entriesStream = ...)`: closed on every exit.
    IOUtils::try_with_resource(
        &mut entries_stream,
        |entries_stream| {
            let read = IOUtils::try_block(|| -> Result<(i32, CompoundEntries)> {
                let version = codec_util::check_index_header(
                    entries_stream.as_mut(),
                    ENTRY_CODEC,
                    VERSION_START,
                    VERSION_CURRENT,
                    segment_id,
                    "",
                )?;
                Ok((version, read_mapping(entries_stream.as_mut())?))
            });
            codec_util::check_footer_after(entries_stream.as_mut(), read)
        },
        |entries_stream| entries_stream.close(),
    )
}

/// Equivalent to `Lucene90CompoundReader.readMapping`
/// (`Lucene90CompoundReader.java:143-157`), which rejects a duplicate id.
///
/// The map is not pre-sized from the count: Java's
/// `HashMap.newHashMap(numEntries)` would size a table from a number read from
/// the file before any entry is verified, which a corrupt count turns into an
/// arbitrarily large allocation. Only the lookup structure differs; the order
/// Java's map would iterate is recomputed where it is observable, in
/// [`Lucene90CompoundReader`]'s file-not-found message.
fn read_mapping(entries_stream: &mut dyn IndexInput) -> Result<CompoundEntries> {
    let num_entries = entries_stream.read_v_int()?;
    let mut mapping = std::collections::HashMap::new();
    for _ in 0..num_entries {
        let id = entries_stream.read_string()?;
        if mapping.contains_key(&id) {
            // `new CorruptIndexException("Duplicate cfs entry id=" + id + " in CFS ", entriesStream)`
            return Err(LuceneError::corrupt_index(
                format!("Duplicate cfs entry id={id} in CFS "),
                entries_stream.to_java_string(),
            ));
        }
        let offset = entries_stream.read_long()?;
        let length = entries_stream.read_long()?;
        // PERF: the map holds the one `String` read, as Java's does
        // (`mapping.put(id, fileEntry)`); the file order the error message
        // needs is the entry's position, not a second copy of the id.
        let order = mapping.len();
        mapping.insert(
            id,
            OrderedEntry {
                order,
                entry: CompoundFileEntry { offset, length },
            },
        );
    }
    Ok(CompoundEntries { mapping })
}

/// A compound-file entry and its position in the entries file.
struct OrderedEntry {
    /// The entry's position in the entries file, the order Java's `HashMap`
    /// was filled in.
    order: usize,
    entry: CompoundFileEntry,
}

/// The entries of a compound file: the lookup map, each entry carrying its
/// position in the entries file, which is the order Java's `HashMap` was
/// filled in.
struct CompoundEntries {
    mapping: std::collections::HashMap<String, OrderedEntry>,
}

impl CompoundEntries {
    /// The entry of `id`, if the compound file has one.
    fn get(&self, id: &str) -> Option<&CompoundFileEntry> {
        self.mapping.get(id).map(|ordered| &ordered.entry)
    }

    /// Renders `entries.keySet()` as Java does: `[a, b]` in the iteration
    /// order of the `HashMap.newHashMap(numEntries)` that `readMapping` fills
    /// in file order (`Lucene90CompoundReader.java:143-157`).
    fn java_key_set(&self) -> String {
        let mut ids: Vec<(&str, usize)> = self
            .mapping
            .iter()
            .map(|(id, ordered)| (id.as_str(), ordered.order))
            .collect();
        ids.sort_unstable_by_key(|&(_, order)| order);
        let capacity = (ids.len() as f64 / 0.75).ceil() as i32;
        let mut java_map =
            crate::util::java_collections::JavaHashMap::<()>::with_initial_capacity(capacity);
        for (id, _) in ids {
            java_map.insert(id.to_string(), ());
        }
        let keys: Vec<&str> = java_map.keys().map(String::as_str).collect();
        format!("[{}]", keys.join(", "))
    }
}

impl CompoundDirectory for Lucene90CompoundReader {
    /// Equivalent to `Lucene90CompoundReader.checkIntegrity()`:
    /// `CodecUtil.checksumEntireFile(handle)`, which reads a clone of the
    /// handle from the start.
    fn check_integrity(&self) -> Result<()> {
        let mut handle = self.handle().clone_input()?;
        codec_util::checksum_entire_file(handle.as_mut())?;
        Ok(())
    }
}

impl Directory for Lucene90CompoundReader {
    /// This directory, for a caller that tests its class (Java's
    /// `getClass()` and `instanceof`).
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn list_all(&self) -> Result<Vec<String>> {
        let mut names: Vec<String> = self
            .entries
            .mapping
            .keys()
            .map(|id| format!("{}{}", self.segment_name, id))
            .collect();
        names.sort();
        Ok(names)
    }

    fn delete_file(&self, _name: &str) -> Result<()> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn file_length(&self, name: &str) -> Result<i64> {
        let id = strip_segment_name(name);
        // `if (e == null) throw new FileNotFoundException(name)`
        self.entries.get(id).map(|e| e.length).ok_or_else(|| {
            LuceneError::from(LuceneErrorKind::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                name.to_string(),
            )))
        })
    }

    fn create_output(&self, _name: &str, _context: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn create_temp_output(
        &self,
        _prefix: &str,
        _suffix: &str,
        _context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn sync(&self, _names: &[&str]) -> Result<()> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    fn sync_metadata(&self) -> Result<()> {
        Ok(())
    }

    fn rename(&self, _source: &str, _dest: &str) -> Result<()> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    /// A slice of the first copy of the data file that suits `context`,
    /// opening a further copy when none does.
    ///
    /// Equivalent to `Lucene90CompoundReader.openInput(String, IOContext)`.
    ///
    /// # Errors
    ///
    /// Returns a "not found" I/O error for a file the compound file does not
    /// hold, [`LuceneErrorKind::AlreadyClosed`] once the reader is closed, and
    /// propagates any error opening or slicing the data file.
    fn open_input(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
        let id = strip_segment_name(name);
        let Some(entry) = self.entries.get(id) else {
            let dat_file_name = segment_file_name(&self.segment_name, "", COMPOUND_FILE_EXTENSION);
            return Err(LuceneError::from(LuceneErrorKind::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "No sub-file with id {id} found in compound file \"{dat_file_name}\" (fileName={name} files: {})",
                    self.entries.java_key_set()
                ),
            ))));
        };
        let mut guard = self.copies.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.closed {
            return Err(LuceneError::already_closed("this Directory is closed"));
        }
        for copy in &mut guard.copies {
            // an inner file keeps the advice it was first opened with on a copy
            let first = copy.contexts.get(id);
            let slice_context = first.map_or(context, |first| first.as_ref());
            let slice = lock_data(&copy.data).slice_with_context(
                name,
                entry.offset,
                entry.length,
                slice_context,
            );
            if first.is_none() {
                // `putIfAbsent` comes before the slice: the entry stays when
                // slicing fails.
                copy.contexts.insert(id.to_string(), owned_context(context));
                return slice;
            }
            let slice = slice?;
            if slice.is_efficient_for(context) {
                return Ok(slice);
            }
        }
        // without advice, like `handle`, so inner files advise their own pages
        let data = match self
            .directory
            .open_input(&self.data_file_name, &*DEFAULT_IO_CONTEXT)
        {
            Ok(data) => data,
            Err(e) if crate::store::is_missing_file(&e) => {
                // an open reader outlives its files, so read through the copy
                // it already holds
                let first = guard
                    .copies
                    .first()
                    .and_then(|copy| copy.contexts.get(id))
                    .expect("INVARIANT: the loop above registered the file on the first copy");
                return self.handle().slice_with_context(
                    name,
                    entry.offset,
                    entry.length,
                    first.as_ref(),
                );
            }
            Err(e) => return Err(e),
        };
        // The copy is registered before it is sliced, so `close` closes it even
        // when slicing fails.
        let data: SharedData = Arc::new(Mutex::new(data));
        guard.copies.push(Copy {
            data: Arc::clone(&data),
            contexts: HashMap::from([(id.to_string(), owned_context(context))]),
        });
        let slice = lock_data(&data).slice_with_context(name, entry.offset, entry.length, context);
        slice
    }

    fn obtain_lock(&self, _name: &str) -> Result<Box<dyn Lock>> {
        Err(LuceneError::unsupported_operation(String::new()))
    }

    /// Marks the reader closed, then closes every copy of the data file.
    ///
    /// Equivalent to `Lucene90CompoundReader.close()`.
    fn close(&self) -> Result<()> {
        let to_close = {
            let mut guard = self.copies.lock().unwrap_or_else(PoisonError::into_inner);
            guard.closed = true;
            std::mem::take(&mut guard.copies)
        };
        IOUtils::close(
            to_close
                .iter()
                .map(|copy| Some(move || lock_data(&copy.data).close())),
        )
    }

    fn get_pending_deletions(&self) -> Result<HashSet<String>> {
        Ok(HashSet::new())
    }

    /// `Lucene90CompoundReader.toString()`
    /// (`Lucene90CompoundReader.java:244-247`), which its [`std::fmt::Display`]
    /// renders.
    fn directory_to_string(&self) -> String {
        self.to_string()
    }
}

impl std::fmt::Display for Lucene90CompoundReader {
    /// Port of `Lucene90CompoundReader.toString()`, which names itself
    /// `CompoundFileDirectory` rather than after its own class and puts the
    /// segment name in double quotes.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "CompoundFileDirectory(segment=\"{}\" in dir={})",
            self.segment_name,
            self.directory.directory_to_string()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codecs::codec_util;
    use crate::codecs::tests::test_segment_info;
    use crate::store::ByteBuffersDirectory;

    fn write_dummy_file(
        dir: &dyn Directory,
        name: &str,
        codec: &str,
        payload: &[u8],
    ) -> Result<()> {
        let mut out = dir.create_output(name, &*crate::store::DEFAULT_IO_CONTEXT)?;
        codec_util::write_index_header(out.as_mut(), codec, 0, &[0u8; 16], "")?;
        out.write_bytes(payload, 0, payload.len())?;
        codec_util::write_footer(out.as_mut())?;
        out.close()?;
        Ok(())
    }

    /// Writes a three-file compound segment `_0` into `dir`.
    fn write_compound(dir: &dyn Directory) -> SegmentInfo {
        let info = test_segment_info("_0", 10);
        info.set_files(HashSet::from([
            "_0.fdt".to_string(),
            "_0.fdx".to_string(),
            "_0.fnm".to_string(),
        ]))
        .unwrap();
        write_dummy_file(dir, "_0.fdt", "DummyStoredFields", b"hello stored fields").unwrap();
        write_dummy_file(dir, "_0.fdx", "DummyStoredFieldsIndex", b"index data").unwrap();
        write_dummy_file(dir, "_0.fnm", "DummyFieldInfos", b"field info bytes").unwrap();
        Lucene90CompoundFormat::new()
            .write(dir, &info, &*crate::store::DEFAULT_IO_CONTEXT)
            .unwrap();
        info
    }

    /// Regression: a failing `write` closes both outputs, as Java's
    /// try-with-resources does (`Lucene90CompoundFormat.java:97-106`); the
    /// headers written before the failure reach the files only through
    /// `close()`. The segment names a file that does not exist, so
    /// `writeCompoundFile` fails on its length.
    #[test]
    fn a_failing_write_closes_both_outputs() {
        let dir = ByteBuffersDirectory::new();
        let info = test_segment_info("_0", 10);
        info.set_files(HashSet::from(["_0.fdt".to_string()]))
            .unwrap();
        let result =
            Lucene90CompoundFormat::new().write(&dir, &info, &*crate::store::DEFAULT_IO_CONTEXT);
        assert!(result.is_err(), "the missing _0.fdt fails the write");
        for name in ["_0.cfs", "_0.cfe"] {
            assert!(
                dir.file_length(name).unwrap() > 0,
                "{name} was closed with its index header"
            );
        }
    }

    /// Replaces `name` in `dir` with `bytes`.
    /// `dir` as the shared handle a compound reader keeps.
    fn shared<D: Directory + 'static>(dir: &Arc<D>) -> Arc<dyn Directory> {
        Arc::clone(dir) as Arc<dyn Directory>
    }

    /// The reader keeps the directory it was opened from and renders it only
    /// in `toString()` (`Lucene90CompoundReader.java:54,69-70,244-247`).
    #[test]
    fn a_reader_keeps_its_directory_and_renders_it_in_to_string() {
        let dir = Arc::new(ByteBuffersDirectory::default());
        let info = write_compound(&*dir);
        let shared_dir = shared(&dir);
        let before = Arc::strong_count(&dir);
        let reader = Lucene90CompoundReader::new(&shared_dir, &info).unwrap();
        assert_eq!(Arc::strong_count(&dir), before + 1);
        let expected = format!(
            "CompoundFileDirectory(segment=\"_0\" in dir={})",
            dir.directory_to_string()
        );
        assert_eq!(reader.to_string(), expected);
        assert_eq!(reader.directory_to_string(), expected);
        drop(reader);
        assert_eq!(Arc::strong_count(&dir), before);
    }

    fn overwrite(dir: &ByteBuffersDirectory, name: &str, bytes: &[u8]) {
        dir.delete_file(name).unwrap();
        let mut out = dir
            .create_output(name, &*crate::store::DEFAULT_IO_CONTEXT)
            .unwrap();
        out.write_bytes(bytes, 0, bytes.len()).unwrap();
        out.close().unwrap();
    }

    fn read_all(dir: &ByteBuffersDirectory, name: &str) -> Vec<u8> {
        let mut input = dir
            .open_input(name, &*crate::store::DEFAULT_IO_CONTEXT)
            .unwrap();
        let mut bytes = vec![0u8; input.length() as usize];
        let len = bytes.len();
        input.read_bytes(Some(&mut bytes), 0, len).unwrap();
        bytes
    }

    /// The data file must be exactly as long as the entries imply: stripping
    /// bytes off the `.cfs` is a `CorruptIndexException`
    /// (`Lucene90CompoundReader.java:98-106`).
    #[test]
    fn a_truncated_data_file_is_rejected_on_open() {
        let dir = Arc::new(ByteBuffersDirectory::default());
        let info = write_compound(&*dir);
        let mut cfs = read_all(&dir, "_0.cfs");
        // Drop sixteen bytes before the footer, keeping a well-formed footer.
        let footer = cfs.split_off(cfs.len() - codec_util::footer_length() as usize);
        cfs.truncate(cfs.len() - 16);
        cfs.extend_from_slice(&footer);
        overwrite(&dir, "_0.cfs", &cfs);
        match Lucene90CompoundReader::new(&shared(&dir), &info) {
            Err(ref __lerr) if let LuceneErrorKind::CorruptIndex { message, .. } = &__lerr.kind => {
                assert!(message.starts_with("length should be "), "{message}")
            }
            other => panic!("expected CorruptIndex, got {other:?}"),
        }
    }

    /// A sub-file and its clones read the one `.cfs` handle, whose NIOFS
    /// channel every clone and slice shares (`NIOFSDirectory.java:95-123,
    /// 182`): once the handle is open, removing the file's name does not stop
    /// a clone from reading it.
    #[cfg(unix)]
    #[test]
    fn niofs_sub_file_clones_share_the_open_handle() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Arc::new(crate::store::NIOFSDirectory::open(tmp.path()).unwrap());
        let info = write_compound(&*dir);
        let reader = Lucene90CompoundReader::new(&shared(&dir), &info).unwrap();
        let input = reader
            .open_input("_0.fdt", &*crate::store::DEFAULT_IO_CONTEXT)
            .unwrap();
        std::fs::remove_file(tmp.path().join("_0.cfs")).unwrap();
        let mut clone = input.clone_input().unwrap();
        codec_util::checksum_entire_file(clone.as_mut()).unwrap();
        let mut slice = input.slice("tail", 0, input.length()).unwrap();
        codec_util::checksum_entire_file(slice.as_mut()).unwrap();
    }

    /// A second entry with an id already read is a `CorruptIndexException`
    /// (`Lucene90CompoundReader.java:143-157`).
    #[test]
    fn a_duplicate_entry_id_is_rejected() {
        let dir = Arc::new(ByteBuffersDirectory::default());
        let info = write_compound(&*dir);
        dir.delete_file("_0.cfe").unwrap();
        let mut out = dir
            .create_output("_0.cfe", &*crate::store::DEFAULT_IO_CONTEXT)
            .unwrap();
        codec_util::write_index_header(out.as_mut(), ENTRY_CODEC, VERSION_CURRENT, &info.id(), "")
            .unwrap();
        out.write_v_int(2).unwrap();
        for _ in 0..2 {
            out.write_string(".fnm").unwrap();
            out.write_long(64).unwrap();
            out.write_long(16).unwrap();
        }
        codec_util::write_footer(out.as_mut()).unwrap();
        out.close().unwrap();
        match Lucene90CompoundReader::new(&shared(&dir), &info) {
            Err(ref __lerr) if let LuceneErrorKind::CorruptIndex { message, .. } = &__lerr.kind => {
                // `"Duplicate cfs entry id=" + id + " in CFS "`, then
                // `CorruptIndexException`'s `" (resource=" + ... + ")"`.
                assert!(
                    message.starts_with("Duplicate cfs entry id=.fnm in CFS  (resource="),
                    "{message}"
                )
            }
            other => panic!("expected CorruptIndex, got {other:?}"),
        }
    }

    /// A missing sub-file is a `FileNotFoundException` that lists the ids in
    /// the iteration order of the `HashMap.newHashMap(numEntries)` filled in
    /// file order (`Lucene90CompoundReader.java:143-157, 175-189`). The files
    /// are sized so that they are packed `.fdx`, `.fnm`, `.fdt`, and the
    /// expected listing is the one OpenJDK 25 prints for
    /// `HashMap.newHashMap(3)` filled with those keys in that order — a
    /// different order from the file's.
    #[test]
    fn a_missing_sub_file_lists_the_ids_in_java_order() {
        let dir = Arc::new(ByteBuffersDirectory::default());
        let info = test_segment_info("_0", 10);
        info.set_files(HashSet::from([
            "_0.fdt".to_string(),
            "_0.fdx".to_string(),
            "_0.fnm".to_string(),
        ]))
        .unwrap();
        write_dummy_file(&*dir, "_0.fdx", "DummyStoredFieldsIndex", b"").unwrap();
        write_dummy_file(&*dir, "_0.fnm", "DummyFieldInfos", &[7u8; 20]).unwrap();
        write_dummy_file(&*dir, "_0.fdt", "DummyStoredFields", &[9u8; 40]).unwrap();
        Lucene90CompoundFormat::new()
            .write(&*dir, &info, &*crate::store::DEFAULT_IO_CONTEXT)
            .unwrap();
        let reader = Lucene90CompoundReader::new(&shared(&dir), &info).unwrap();
        let Err(err) = reader.open_input("_0.tim", &*crate::store::DEFAULT_IO_CONTEXT) else {
            panic!("a missing sub-file must not open")
        };
        let LuceneErrorKind::Io(io) = &err.kind else {
            panic!("expected a FileNotFoundException, got {err:?}")
        };
        assert_eq!(io.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(
            io.to_string(),
            "No sub-file with id .tim found in compound file \"_0.cfs\" (fileName=_0.tim files: [.fnm, .fdx, .fdt])"
        );
        match reader.file_length("_0.tim") {
            Err(ref __lerr) if let LuceneErrorKind::Io(io) = &__lerr.kind => {
                assert_eq!(io.to_string(), "_0.tim")
            }
            other => panic!("expected a FileNotFoundException, got {other:?}"),
        }
    }

    /// Each sub-file is a slice `(name, offset, length, context)` of a copy of
    /// the data file (`Lucene90CompoundReader.java:172-216`): the slice is described by the
    /// sub-file's name within the data file, and `checkIntegrity` checksums
    /// the whole data file (`Lucene90CompoundReader.java:254-257`).
    #[test]
    fn sub_files_are_slices_of_the_data_file() {
        let dir = Arc::new(ByteBuffersDirectory::default());
        let info = write_compound(&*dir);
        let reader = Lucene90CompoundReader::new(&shared(&dir), &info).unwrap();
        reader.check_integrity().unwrap();
        let input = reader
            .open_input("_0.fnm", &*crate::store::DEFAULT_IO_CONTEXT)
            .unwrap();
        assert!(
            input.resource_description().contains("[slice=_0.fnm]"),
            "{}",
            input.resource_description()
        );

        // A flipped payload byte inside the data file fails the whole-file
        // checksum.
        let mut cfs = read_all(&dir, "_0.cfs");
        let at = cfs.len() / 2;
        cfs[at] ^= 0xFF;
        overwrite(&dir, "_0.cfs", &cfs);
        let reader = Lucene90CompoundReader::new(&shared(&dir), &info).unwrap();
        assert!(reader.check_integrity().is_err());
    }

    #[test]
    fn round_trip_small_files() {
        let dir = Arc::new(ByteBuffersDirectory::default());
        let format = Lucene90CompoundFormat::new();
        let info = test_segment_info("_0", 10);
        info.set_files(HashSet::from([
            "_0.fdt".to_string(),
            "_0.fdx".to_string(),
            "_0.fnm".to_string(),
        ]))
        .unwrap();

        write_dummy_file(&*dir, "_0.fdt", "DummyStoredFields", b"hello stored fields").unwrap();
        write_dummy_file(&*dir, "_0.fdx", "DummyStoredFieldsIndex", b"index data").unwrap();
        write_dummy_file(&*dir, "_0.fnm", "DummyFieldInfos", b"field info bytes").unwrap();

        format
            .write(&*dir, &info, &*crate::store::DEFAULT_IO_CONTEXT)
            .unwrap();

        let reader = format.get_compound_reader(&shared(&dir), &info).unwrap();

        let mut names = reader.list_all().unwrap();
        names.sort();
        assert_eq!(names, vec!["_0.fdt", "_0.fdx", "_0.fnm"]);

        assert_eq!(
            reader.file_length("_0.fdt").unwrap(),
            dir.file_length("_0.fdt").unwrap()
        );

        let mut input = reader
            .open_input("_0.fdt", &*crate::store::DEFAULT_IO_CONTEXT)
            .unwrap();
        let len = input.length() as usize;
        let mut bytes = vec![0u8; len];
        input.read_bytes(Some(&mut bytes), 0, len).unwrap();

        let mut original = dir
            .open_input("_0.fdt", &*crate::store::DEFAULT_IO_CONTEXT)
            .unwrap();
        let orig_len = original.length() as usize;
        let mut orig_bytes = vec![0u8; orig_len];
        original
            .read_bytes(Some(&mut orig_bytes), 0, orig_len)
            .unwrap();

        assert_eq!(bytes, orig_bytes);
    }
}
