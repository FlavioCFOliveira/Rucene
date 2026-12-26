//! Lucene 9.9 segment-info format.
//!
//! Ported from `org.apache.lucene.codecs.lucene99.Lucene99SegmentInfoFormat`.

#![deny(unsafe_code)]

use std::sync::Arc;

use crate::codecs::codec_util;
use crate::codecs::segment_info::SegmentInfoFormat;
use crate::codecs::stub::SegmentInfo;
use crate::error::{LuceneError, Result};
use crate::index::index_file_names::{
    parse_segment_name, segment_file_name, SEGMENT_INFO_EXTENSION,
};
use crate::search::write_sort;
use crate::store::{DataInput, Directory, IOContext, IndexInput, IndexOutput};
use crate::util::{IOUtils, Version};

const CODEC_NAME: &str = "Lucene90SegmentInfo";
const VERSION_START: i32 = 0;
const VERSION_CURRENT: i32 = VERSION_START;

/// Lucene 9.9 segment-info format.
///
/// Equivalent to `org.apache.lucene.codecs.lucene99.Lucene99SegmentInfoFormat`.
#[derive(Debug, Default, Clone, Copy)]
pub struct Lucene99SegmentInfoFormat;

impl Lucene99SegmentInfoFormat {
    /// Creates a new segment-info format instance.
    pub fn new() -> Self {
        Self
    }
}

impl SegmentInfoFormat for Lucene99SegmentInfoFormat {
    fn name(&self) -> &str {
        "Lucene99SegmentInfo"
    }

    fn read(
        &self,
        directory: Arc<dyn Directory>,
        segment_name: &str,
        segment_id: &[u8],
        _context: &dyn IOContext,
    ) -> Result<SegmentInfo> {
        let file_name = segment_file_name(segment_name, "", SEGMENT_INFO_EXTENSION);
        let mut input = directory.open_checksum_input(&file_name)?;

        IOUtils::try_with_resource(
            &mut input,
            |input| {
                let result = IOUtils::try_block(|| {
                    codec_util::check_index_header(
                        input.as_mut(),
                        CODEC_NAME,
                        VERSION_START,
                        VERSION_CURRENT,
                        segment_id,
                        "",
                    )?;
                    parse_segment_info(directory, input.as_mut(), segment_name, segment_id)
                });
                // `finally { CodecUtil.checkFooter(input, priorE); }` inside the
                // try-with-resources (`Lucene99SegmentInfoFormat.java:103-104`).
                codec_util::check_footer_after(input.as_mut(), result)
            },
            |input| input.close(),
        )
    }

    fn write(
        &self,
        directory: &dyn Directory,
        info: &SegmentInfo,
        context: &dyn IOContext,
    ) -> Result<()> {
        let file_name = segment_file_name(&info.name, "", SEGMENT_INFO_EXTENSION);
        // `try (IndexOutput output = dir.createOutput(fileName, ioContext))`
        // (`Lucene99SegmentInfoFormat.java:174-183`): the output is closed
        // whether or not the body throws; a failure of the body wins, and the
        // failure of the close it triggers is suppressed.
        let mut output = directory.create_output(&file_name, context)?;
        IOUtils::try_with_resource(
            &mut output,
            |output| {
                // Only add the file once we've successfully created it, else IFD
                // assert can trip (`Lucene99SegmentInfoFormat.java:175-176`).
                info.add_file(file_name.clone())?;

                codec_util::write_index_header(
                    output.as_mut(),
                    CODEC_NAME,
                    VERSION_CURRENT,
                    &info.id(),
                    "",
                )?;
                write_segment_info(output.as_mut(), info)?;
                codec_util::write_footer(output.as_mut())
            },
            |output| output.close(),
        )
    }
}

fn parse_segment_info(
    directory: Arc<dyn Directory>,
    input: &mut dyn DataInput,
    segment_name: &str,
    segment_id: &[u8],
) -> Result<SegmentInfo> {
    // `Lucene99SegmentInfoFormat.java:112`: no check of the major version on
    // read; only `write` rejects one below 7.
    let version = Version::from_bits(input.read_int()?, input.read_int()?, input.read_int()?)?;

    let has_min_version = input.read_byte()?;
    let min_version = match has_min_version {
        0 => None,
        1 => Some(Version::from_bits(
            input.read_int()?,
            input.read_int()?,
            input.read_int()?,
        )?),
        _ => {
            // `Lucene99SegmentInfoFormat.java:122-123`.
            return Err(LuceneError::corrupt_index(
                format!("Illegal boolean value {}", has_min_version as i8),
                input.to_java_string(),
            ));
        }
    };

    let doc_count = input.read_int()?;
    if doc_count < 0 {
        return Err(LuceneError::corrupt_index(
            format!("invalid docCount: {doc_count}"),
            input.to_java_string(),
        ));
    }

    let is_compound_file = input.read_byte()? == SegmentInfo::YES as u8;
    let has_blocks = input.read_byte()? == SegmentInfo::YES as u8;

    let diagnostics = input.read_map_of_strings()?;
    let files = input.read_set_of_strings()?;
    let attributes = input.read_map_of_strings()?;
    let index_sort = read_segment_sort(input)?;

    let id: [u8; 16] = segment_id
        .try_into()
        .expect("INVARIANT: the index header check matched the segment id against 16 bytes");

    // PERF: the read maps are moved into the segment, not copied: Java's
    // constructor `Map.copyOf`s them, sharing their `String`s
    // (`SegmentInfo.java:137,142`).
    let info = SegmentInfo::new_without_codec(
        directory,
        version,
        min_version,
        segment_name.to_string(),
        doc_count,
        is_compound_file,
        has_blocks,
        diagnostics.into_std(),
        id,
        attributes.into_std(),
        index_sort,
    )?;
    info.set_files(files)?;
    Ok(info)
}

/// Reads the segment's index sort: a field count, then each sort field as its
/// provider name followed by what that provider wrote.
///
/// Equivalent to the index-sort block of `Lucene99SegmentInfoFormat.read`,
/// which resolves every provider name through `SortFieldProvider.forName` and
/// lets it read its sort field — so a `BinarySortField`, a
/// `SortedNumericSortField` or a `SortedSetSortField` index sort reads back as
/// written. [`read_sort`](crate::search::read_sort) is that resolution.
fn read_segment_sort(input: &mut dyn DataInput) -> Result<Option<crate::search::Sort>> {
    crate::search::read_sort(input)
}

fn write_segment_info(output: &mut dyn IndexOutput, info: &SegmentInfo) -> Result<()> {
    let version = info.version();
    if version.major < 7 {
        // `Lucene99SegmentInfoFormat.java:186-190`: `" segment=" + si`, the
        // segment's `toString()`.
        return Err(LuceneError::illegal_argument(format!(
            "invalid major version: should be >= 7 but got: {} segment={}",
            version.major,
            info.to_string_with_del_count(0)
        )));
    }

    output.write_int(version.major as i32)?;
    output.write_int(version.minor as i32)?;
    output.write_int(version.bugfix as i32)?;

    if let Some(min_version) = info.min_version() {
        output.write_byte(1)?;
        output.write_int(min_version.major as i32)?;
        output.write_int(min_version.minor as i32)?;
        output.write_int(min_version.bugfix as i32)?;
    } else {
        output.write_byte(0)?;
    }

    debug_assert!(version.prerelease == 0);
    output.write_int(info.max_doc()?)?;
    output.write_byte(if info.get_use_compound_file() {
        SegmentInfo::YES as u8
    } else {
        SegmentInfo::NO as u8
    })?;
    output.write_byte(if info.get_has_blocks() {
        SegmentInfo::YES as u8
    } else {
        SegmentInfo::NO as u8
    })?;

    output.write_map_of_strings(info.get_diagnostics())?;

    let files = info.files_ordered()?;
    for file in files.iter() {
        if parse_segment_name(file) != info.name {
            // `Lucene99SegmentInfoFormat.java:214-218`: `", got=" + files`, the
            // whole set as `AbstractCollection.toString()` prints it.
            let all: Vec<&str> = files.iter().map(String::as_str).collect();
            return Err(LuceneError::illegal_argument(format!(
                "invalid files: expected segment={}, got=[{}]",
                info.name,
                all.join(", ")
            )));
        }
    }
    output.write_set_of_strings(&files)?;
    output.write_map_of_strings(&info.get_attributes_ordered())?;

    write_segment_sort(output, info.index_sort())?;
    Ok(())
}

/// Writes the segment's index sort, using the same "unsorted" encoding
/// [`read_segment_sort`] decodes.
///
/// Java writes `numSortFields = indexSort == null ? 0 : indexSort.getSort().length`
/// (`Lucene99SegmentInfoFormat.java:223-234`), because `SegmentInfo.getIndexSort()`
/// returns `null` for an unsorted segment.
///
/// [`SegmentInfo`] carries `None` for an unsorted segment.
fn write_segment_sort(
    output: &mut dyn IndexOutput,
    sort: Option<&crate::search::Sort>,
) -> Result<()> {
    let Some(sort) = sort else {
        output.write_v_int(0)?;
        return Ok(());
    };
    write_sort(output, sort)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codecs::tests::test_segment_info;
    use crate::error::LuceneErrorKind;
    use crate::search::{Sort, SortField, SortFieldType};
    use crate::store::ByteBuffersDirectory;
    use std::collections::HashSet;

    /// Regression (rmp #351): `write` is a try-with-resources over the
    /// output (`Lucene99SegmentInfoFormat.java:174-183`), so a body that
    /// throws still closes the `.si` output, and its failure is the one
    /// raised.
    #[test]
    fn a_failed_write_closes_the_output() {
        let (dir, _tracking, log) = crate::codecs::tests::tracking_directory();
        let info = SegmentInfo::new(
            Arc::new(ByteBuffersDirectory::default()),
            Version::from_bits(6, 0, 0).unwrap(),
            None,
            "_0".to_string(),
            1,
            false,
            false,
            Arc::new(crate::codecs::tests::DummyCodec::new("Dummy")),
            std::collections::HashMap::new(),
            [0u8; crate::util::string_helper::ID_LENGTH],
            std::collections::HashMap::new(),
            None,
        )
        .unwrap();
        let error = Lucene99SegmentInfoFormat::new()
            .write(dir.as_ref(), &info, &*crate::store::DEFAULT_IO_CONTEXT)
            .unwrap_err();
        assert!(
            matches!(&error.kind, LuceneErrorKind::IllegalArgument { message: m, .. } if m.contains("invalid major version")),
            "{error:?}"
        );
        assert_eq!(log.close_count("_0.si"), 1);
    }

    #[test]
    fn round_trip_segment_info() {
        let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::default());
        let format = Lucene99SegmentInfoFormat::new();
        let mut info = test_segment_info("_0", 42);
        info.set_diagnostics(
            [("source".to_string(), "test".to_string())]
                .into_iter()
                .collect(),
        );
        info.set_files(HashSet::from(["_0.fnm".to_string(), "_0.fdt".to_string()]))
            .unwrap();
        info.set_use_compound_file(true);
        info.set_index_sort(Some(
            Sort::new_fields(vec![SortField::new(
                Some("id".to_string()),
                SortFieldType::String,
            )
            .unwrap()])
            .unwrap(),
        ));

        format
            .write(dir.as_ref(), &info, &*crate::store::DEFAULT_IO_CONTEXT)
            .unwrap();

        let read = format
            .read(
                Arc::clone(&dir),
                "_0",
                &info.id(),
                &*crate::store::DEFAULT_IO_CONTEXT,
            )
            .unwrap();

        assert_eq!(read.name, info.name);
        assert_eq!(read.max_doc().unwrap(), info.max_doc().unwrap());
        assert_eq!(read.get_use_compound_file(), info.get_use_compound_file());
        assert_eq!(read.get_has_blocks(), info.get_has_blocks());
        assert_eq!(read.version(), info.version());
        assert_eq!(read.min_version(), info.min_version());

        let mut read_files: Vec<String> = read.files().unwrap().into_iter().collect();
        let mut info_files: Vec<String> = info.files().unwrap().into_iter().collect();
        read_files.sort();
        info_files.sort();
        assert_eq!(read_files, info_files);

        assert_eq!(read.get_diagnostics(), info.get_diagnostics());
        assert_eq!(read.index_sort(), info.index_sort());
    }
}
