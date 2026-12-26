//! Codec header/footer helpers ported from `org.apache.lucene.codecs.CodecUtil`.
//!
//! Every Lucene index file begins with a versioned codec header and ends with a
//! CRC-32 footer. This module writes and validates those envelopes so that
//! Rucene produces byte-compatible index files with Apache Lucene Core 10.6.1.
//!
//! # Layout
//!
//! CodecHeader --&gt; Magic,CodecName,Version
//!
//! IndexHeader --&gt; CodecHeader,ObjectID,ObjectSuffix
//!
//! CodecFooter --&gt; Magic,AlgorithmID,Checksum

#![deny(unsafe_code)]

use crate::{
    error::LuceneError,
    store::{
        BufferedChecksumIndexInput, ChecksumIndexInput, DataInput, DataOutput, IndexInput,
        IndexOutput,
    },
    util::string_helper::{StringHelper, ID_LENGTH},
    util::{BytesRef, IOUtils, Thrown},
    LuceneErrorKind, Result,
};

// -----------------------------------------------------------------------------
// Magic constants
// -----------------------------------------------------------------------------

/// Constant that identifies the start of a codec header.
///
/// Equivalent to `CodecUtil.CODEC_MAGIC` in Lucene.
pub const CODEC_MAGIC: i32 = 0x3fd76c17;

/// Constant that identifies the start of a codec footer.
///
/// Equivalent to `CodecUtil.FOOTER_MAGIC` in Lucene (`~CODEC_MAGIC`).
pub const FOOTER_MAGIC: i32 = !CODEC_MAGIC;

/// Length in bytes of a codec footer.
///
/// Equivalent to `CodecUtil.footerLength()`.
pub const fn footer_length() -> i32 {
    16
}

// -----------------------------------------------------------------------------
// Header writing
// -----------------------------------------------------------------------------

/// Writes a codec header.
///
/// Layout: `CODEC_MAGIC` (big-endian int), codec name (Lucene string), version
/// (big-endian int).
///
/// # Errors
///
/// Returns `LuceneErrorKind::IllegalArgument` if `codec` is not simple ASCII or is
/// 128 characters or longer.
///
/// Equivalent to `CodecUtil.writeHeader`.
pub fn write_header(out: &mut dyn DataOutput, codec: &str, version: i32) -> Result<()> {
    validate_codec_name(codec)?;
    write_be_int(out, CODEC_MAGIC)?;
    out.write_string(codec)?;
    write_be_int(out, version)?;
    Ok(())
}

/// Writes an index header.
///
/// Layout: codec header, 16-byte object id, suffix length byte, suffix bytes.
///
/// # Errors
///
/// Returns `LuceneErrorKind::IllegalArgument` if `codec` or `suffix` are not
/// simple ASCII, if `id` is not exactly 16 bytes, or if `suffix` is 256
/// characters or longer.
///
/// Equivalent to `CodecUtil.writeIndexHeader`.
pub fn write_index_header(
    out: &mut dyn DataOutput,
    codec: &str,
    version: i32,
    id: &[u8],
    suffix: &str,
) -> Result<()> {
    if id.len() != ID_LENGTH {
        // `CodecUtil.java:123-125`.
        return Err(LuceneError::illegal_argument(format!(
            "Invalid id: {}",
            StringHelper::id_to_string(Some(id))
        )));
    }
    write_header(out, codec, version)?;
    out.write_bytes(id, 0, id.len())?;
    let suffix_bytes = validate_suffix(suffix)?;
    out.write_byte(suffix_bytes.length as u8)?;
    out.write_bytes(
        &suffix_bytes.bytes,
        suffix_bytes.offset,
        suffix_bytes.length,
    )?;
    Ok(())
}

/// Returns the length of a codec header for `codec`.
///
/// Equivalent to `CodecUtil.headerLength`.
pub fn header_length(codec: &str) -> i32 {
    9 + codec.len() as i32
}

/// Returns the length of an index header for `codec` and `suffix`.
///
/// Equivalent to `CodecUtil.indexHeaderLength`.
pub fn index_header_length(codec: &str, suffix: &str) -> i32 {
    header_length(codec) + ID_LENGTH as i32 + 1 + suffix.len() as i32
}

/// The codec-name check of `CodecUtil.writeHeader` (`CodecUtil.java:78-82`):
/// `new BytesRef(codec)` must hold as many bytes as `codec` has UTF-16 code
/// units — which only simple ASCII does — and fewer than 128.
fn validate_codec_name(codec: &str) -> Result<()> {
    let bytes = BytesRef::from_char_sequence(codec);
    if bytes.length != codec.encode_utf16().count() || bytes.length >= 128 {
        return Err(LuceneError::illegal_argument(format!(
            "codec must be simple ASCII, less than 128 characters in length [got {}]",
            codec
        )));
    }
    Ok(())
}

/// The suffix check of `CodecUtil.writeIndexHeader` (`CodecUtil.java:128-132`),
/// which returns the `new BytesRef(suffix)` it checked so that its bytes are
/// the ones written.
fn validate_suffix(suffix: &str) -> Result<BytesRef> {
    let suffix_bytes = BytesRef::from_char_sequence(suffix);
    if suffix_bytes.length != suffix.encode_utf16().count() || suffix_bytes.length >= 256 {
        return Err(LuceneError::illegal_argument(format!(
            "suffix must be simple ASCII, less than 256 characters in length [got {}]",
            suffix
        )));
    }
    Ok(suffix_bytes)
}

// -----------------------------------------------------------------------------
// Header validation
// -----------------------------------------------------------------------------

/// Reads and validates a codec header.
///
/// # Errors
///
/// Returns `LuceneErrorKind::CorruptIndex` if the magic or codec name do not match,
/// and `LuceneErrorKind::IndexFormatTooOld` or `LuceneErrorKind::IndexFormatTooNew` if
/// the version is outside the supported range.
///
/// Equivalent to `CodecUtil.checkHeader` (`CodecUtil.java:182-194`): a magic
/// mismatch raises `CorruptIndexException(String, DataInput)`, whose resource
/// is the input's `toString()`.
pub fn check_header(
    input: &mut dyn DataInput,
    codec: &str,
    min_version: i32,
    max_version: i32,
) -> Result<i32> {
    // Safety to guard against reading a bogus string:
    let actual_header = read_be_int(input)?;
    if actual_header != CODEC_MAGIC {
        return Err(LuceneError::corrupt_index(
            format!(
                "codec header mismatch: actual header={actual_header} vs expected header={CODEC_MAGIC}"
            ),
            input.to_java_string(),
        ));
    }
    check_header_no_magic(input, codec, min_version, max_version)
}

/// Like [`check_header`], but assumes the magic int has already been consumed.
///
/// Equivalent to `CodecUtil.checkHeaderNoMagic` (`CodecUtil.java:201-218`).
/// Each failure raises Java's exception with the input's `toString()` as its
/// resource, taken when the failure is detected, as Java's constructors take
/// it.
///
/// # Errors
///
/// Returns [`LuceneErrorKind::CorruptIndex`] when the codec name differs from
/// `codec` (`CorruptIndexException(String, DataInput)`),
/// [`LuceneErrorKind::IndexFormatTooOld`] when the version is below
/// `min_version` and [`LuceneErrorKind::IndexFormatTooNew`] when it is above
/// `max_version` (their `(DataInput, int, int, int)` constructors), and
/// propagates any I/O error.
pub fn check_header_no_magic(
    input: &mut dyn DataInput,
    codec: &str,
    min_version: i32,
    max_version: i32,
) -> Result<i32> {
    let actual_codec = input.read_string()?;
    if actual_codec != codec {
        return Err(LuceneError::corrupt_index(
            format!("codec mismatch: actual codec={actual_codec} vs expected codec={codec}"),
            input.to_java_string(),
        ));
    }

    let actual_version = read_be_int(input)?;
    if actual_version < min_version {
        return Err(LuceneError::index_format_too_old(
            input.to_java_string(),
            actual_version,
            min_version,
            max_version,
        ));
    }
    if actual_version > max_version {
        return Err(LuceneError::index_format_too_new(
            input.to_java_string(),
            actual_version,
            min_version,
            max_version,
        ));
    }

    Ok(actual_version)
}

/// Reads and validates an index header.
///
/// Equivalent to `CodecUtil.checkIndexHeader`.
pub fn check_index_header(
    input: &mut dyn DataInput,
    codec: &str,
    min_version: i32,
    max_version: i32,
    expected_id: &[u8],
    expected_suffix: &str,
) -> Result<i32> {
    let version = check_header(input, codec, min_version, max_version)?;
    check_index_header_id(input, expected_id)?;
    check_index_header_suffix(input, expected_suffix)?;
    Ok(version)
}

/// Verifies that `input` starts with an index header whose object id matches
/// `expected_id`, and copies that header verbatim into `out`.
///
/// The codec name, version and suffix cannot be verified here, so they are
/// passed through unchanged; only the magic and the object id are checked.
/// This is what the compound-file writer uses when it folds a sub-file into a
/// `.cfs`.
///
/// # Errors
///
/// Returns [`LuceneErrorKind::CorruptIndex`] when `input` is too small to hold a
/// header and a footer, when the first four bytes are not [`CODEC_MAGIC`], or
/// when the object id does not match `expected_id`; propagates any I/O error.
/// Each failure is Java's `CorruptIndexException(String, DataInput)`, whose
/// resource is the input's `toString()`.
///
/// Equivalent to `org.apache.lucene.codecs.CodecUtil#verifyAndCopyIndexHeader`
/// (`CodecUtil.java:274-314`).
pub fn verify_and_copy_index_header(
    input: &mut dyn IndexInput,
    out: &mut dyn DataOutput,
    expected_id: &[u8],
) -> Result<()> {
    // make sure it's large enough to have a header and footer
    if input.length() < (footer_length() + header_length("")) as i64 {
        // `CodecUtil.java:277-283`.
        return Err(LuceneError::corrupt_index(
            format!(
                "compound sub-files must have a valid codec header and footer: file is too small ({} bytes)",
                input.length()
            ),
            input.to_java_string(),
        ));
    }

    let actual_header = read_be_int(input)?;
    if actual_header != CODEC_MAGIC {
        // `CodecUtil.java:286-293`.
        return Err(LuceneError::corrupt_index(
            format!(
                "compound sub-files must have a valid codec header and footer: codec header mismatch: actual header={actual_header} vs expected header={CODEC_MAGIC}"
            ),
            input.to_java_string(),
        ));
    }

    // we can't verify these, so we pass-through:
    let codec = input.read_string()?;
    let version = read_be_int(input)?;

    // verify id:
    check_index_header_id(input, expected_id)?;

    // we can't verify extension either, so we pass-through:
    let suffix_length = input.read_byte()? as usize;
    let mut suffix_bytes = vec![0u8; suffix_length];
    input.read_bytes(Some(&mut suffix_bytes), 0, suffix_length)?;

    // now write the header we just verified
    write_be_int(out, CODEC_MAGIC)?;
    out.write_string(&codec)?;
    write_be_int(out, version)?;
    out.write_bytes(expected_id, 0, expected_id.len())?;
    out.write_byte(suffix_length as u8)?;
    out.write_bytes(&suffix_bytes, 0, suffix_length)?;
    Ok(())
}

/// Reads and validates the 16-byte object id of an index header.
///
/// Equivalent to `CodecUtil.checkIndexHeaderID` (`CodecUtil.java:363-375`):
/// the id is read first and compared with `Arrays.equals`, so an expected id
/// of the wrong length is simply a mismatch, rendered by
/// `StringHelper.idToString` with its `(INVALID FORMAT)` mark.
///
/// # Errors
///
/// Returns [`LuceneErrorKind::CorruptIndex`] when the id differs from
/// `expected_id` (`CorruptIndexException(String, DataInput)`, whose resource
/// is the input's `toString()`), and propagates any I/O error.
pub fn check_index_header_id(input: &mut dyn DataInput, expected_id: &[u8]) -> Result<()> {
    let mut id = [0u8; ID_LENGTH];
    input.read_bytes(Some(&mut id), 0, ID_LENGTH)?;
    if id != expected_id {
        return Err(LuceneError::corrupt_index(
            format!(
                "file mismatch, expected id={}, got={}",
                StringHelper::id_to_string(Some(expected_id)),
                StringHelper::id_to_string(Some(&id))
            ),
            input.to_java_string(),
        ));
    }
    Ok(())
}

/// Reads and validates the suffix of an index header.
///
/// Equivalent to `CodecUtil.checkIndexHeaderSuffix` (`CodecUtil.java:378-389`).
/// The suffix bytes are decoded as `new String(suffixBytes, UTF_8)` does,
/// replacing each malformed sequence with U+FFFD rather than failing.
///
/// # Errors
///
/// Returns [`LuceneErrorKind::CorruptIndex`] when the suffix differs from
/// `expected_suffix` (`CorruptIndexException(String, DataInput)`, whose
/// resource is the input's `toString()`), and propagates any I/O error.
pub fn check_index_header_suffix(input: &mut dyn DataInput, expected_suffix: &str) -> Result<()> {
    let suffix_length = input.read_byte()? as usize;
    let mut suffix_bytes = vec![0u8; suffix_length];
    input.read_bytes(Some(&mut suffix_bytes), 0, suffix_length)?;
    let suffix = crate::util::java_fmt::java_utf8_to_string(&suffix_bytes);
    if suffix != expected_suffix {
        return Err(LuceneError::corrupt_index(
            format!("file mismatch, expected suffix={expected_suffix}, got={suffix}"),
            input.to_java_string(),
        ));
    }
    Ok(())
}

// -----------------------------------------------------------------------------
// Footer writing and validation
// -----------------------------------------------------------------------------

/// Writes a codec footer.
///
/// Layout: `FOOTER_MAGIC` (big-endian int), algorithm id 0 (big-endian int),
/// CRC-32 of all preceding bytes (big-endian long).
///
/// Equivalent to `CodecUtil.writeFooter`.
pub fn write_footer(out: &mut dyn IndexOutput) -> Result<()> {
    write_be_int(out, FOOTER_MAGIC)?;
    write_be_int(out, 0)?;
    write_crc(out)?;
    Ok(())
}

/// Validates the footer and returns the computed checksum.
///
/// # Errors
///
/// Returns `LuceneErrorKind::CorruptIndex` if the footer is malformed or the
/// checksum does not match.
///
/// Equivalent to `CodecUtil.checkFooter(ChecksumIndexInput)`.
pub fn check_footer(input: &mut dyn ChecksumIndexInput) -> Result<i64> {
    validate_footer(input)?;
    let actual_checksum = input.get_checksum()?;
    let expected_checksum = read_crc(input)?;
    if expected_checksum != actual_checksum {
        // `CorruptIndexException(..., in)` (`CodecUtil.java:436-442`).
        return Err(LuceneError::corrupt_index(
            format!(
                "checksum failed (hardware problem?) : expected={:x} actual={:x}",
                expected_checksum, actual_checksum
            ),
            input.to_java_string(),
        ));
    }
    Ok(actual_checksum)
}

/// Validates the footer of an input whose entries already failed to decode.
///
/// Equivalent to `CodecUtil.checkFooter(ChecksumIndexInput, Throwable)`
/// (`CodecUtil.java:470-516`), which every codec's metadata reader uses inside
/// a `finally`: the entries are parsed first and the footer is verified
/// afterwards, whatever happened. Java decides which failure explains the
/// file:
///
/// * the footer is unreachable, because the entry decoder already read into it
///   — a `CorruptIndexException` "checksum status indeterminate" is thrown,
///   with `prior` suppressed;
/// * the footer is corrupt — that `CorruptIndexException` is thrown, with
///   `prior` suppressed;
/// * the checksum passes, or verifying it fails with anything but a
///   `CorruptIndexException` — `prior` itself is rethrown, of its own type.
///
/// The error returned therefore has Java's class, Java's `getMessage()` and
/// Java's `getSuppressed()`: `prior` under the thrown corruption, or the note
/// ("checksum passed (...). possibly transient resource issue, or a Lucene or
/// JVM bug", none for an `IndexFormatTooOldException`, or "checksum status
/// indeterminate: unexpected exception") under the rethrown `prior`.
///
/// The note's `CorruptIndexException(message, in, t)` carries no cause:
/// [`LuceneErrorKind::CorruptIndex`] has no cause field (a limit of that variant,
/// not of this method).
///
/// Returning the error rather than a `Result` mirrors the fact that this is
/// only ever called when something has already gone wrong.
pub fn check_footer_with_prior(
    input: &mut dyn ChecksumIndexInput,
    mut prior: LuceneError,
) -> LuceneError {
    match footer_verdict(input) {
        // `corruptException.addSuppressed(priorException); throw corruptException;`
        FooterVerdict::Corrupt(mut corruption) => {
            corruption.add_suppressed(prior);
            corruption
        }
        FooterVerdict::Passed(_) if is_format_too_old(&prior) => prior,
        FooterVerdict::Passed(status) | FooterVerdict::Unknown(status) => {
            prior.add_suppressed(status);
            prior
        }
    }
}

/// [`check_footer_with_prior`] for a `priorException` that may be a panic: the
/// footer is checked after a panic too, as Java's `catch (Throwable)` hands
/// every throwable to `checkFooter`.
///
/// A corrupt footer gives the corruption, with the panic suppressed into it as
/// the error it stands for. Otherwise the panic itself is given back; the
/// checksum status is added to it when its payload is a [`LuceneError`], and
/// dropped when it is a text, which has no place for a suppressed error.
pub fn check_footer_with_thrown(input: &mut dyn ChecksumIndexInput, mut prior: Thrown) -> Thrown {
    match footer_verdict(input) {
        FooterVerdict::Corrupt(corruption) => {
            let mut corruption = Thrown::Error(corruption);
            corruption.add_suppressed(prior);
            corruption
        }
        FooterVerdict::Passed(_) if is_format_too_old(&prior.to_error()) => prior,
        FooterVerdict::Passed(status) | FooterVerdict::Unknown(status) => {
            prior.add_suppressed(Thrown::Error(status));
            prior
        }
    }
}

/// `priorException instanceof IndexFormatTooOldException`.
///
/// If the index format is too old and no corruption, do not add checksums
/// matching message since this may tend to unnecessarily alarm people who see
/// "JVM bug" in their logs.
fn is_format_too_old(prior: &LuceneError) -> bool {
    matches!(prior.kind(), LuceneErrorKind::IndexFormatTooOld { .. })
}

/// What the `try` statement of `CodecUtil.checkFooter(ChecksumIndexInput,
/// Throwable)` finds about the footer (`CodecUtil.java:475-514`).
enum FooterVerdict {
    /// `catch (CorruptIndexException corruptException)`: the exception to throw.
    Corrupt(LuceneError),
    /// The checksum matched: the status to suppress into the prior exception.
    Passed(LuceneError),
    /// `catch (Throwable t)`: the status to suppress into the prior exception.
    Unknown(LuceneError),
}

/// Checks the footer after a failure, skipping any unread bytes.
fn footer_verdict(input: &mut dyn ChecksumIndexInput) -> FooterVerdict {
    // `catch (Throwable t)` (`CodecUtil.java:509-513`) also catches the
    // unchecked throwables the input raises: a panic here, such as the
    // `RuntimeException` a closed test input throws from `length()`.
    let checked = IOUtils::try_block(|| {
        let remaining = input.length() - input.file_pointer()?;
        if remaining < footer_length() as i64 {
            // corruption caused us to read into the checksum footer already: we can't proceed
            return Err(LuceneError::corrupt_index(
                format!(
                    "checksum status indeterminate: remaining={remaining}; please run \
                     checkindex for more details"
                ),
                input.resource_description(),
            ));
        }
        // Java skips the unread bytes rather than seeking, because the digest must
        // cover them; this input's `seek` is the forward-only, checksum-preserving
        // one for the same reason.
        let target = input.length() - footer_length() as i64;
        ChecksumIndexInput::seek(input, target)?;
        check_footer(input)
    });
    match checked {
        Ok(checksum) => FooterVerdict::Passed(LuceneError::corrupt_index(
            format!(
                "checksum passed ({checksum:x}). possibly transient resource issue, \
                 or a Lucene or JVM bug"
            ),
            input.to_java_string(),
        )),
        Err(Thrown::Error(corruption))
            if matches!(corruption.kind(), LuceneErrorKind::CorruptIndex { .. }) =>
        {
            FooterVerdict::Corrupt(corruption)
        }
        // catch-all for things that shouldn't go wrong (e.g. OOM during readInt) but could...
        Err(_) => FooterVerdict::Unknown(LuceneError::corrupt_index(
            "checksum status indeterminate: unexpected exception",
            input.to_java_string(),
        )),
    }
}

/// Validates the footer of a metadata input once its entries were read,
/// whatever reading them returned.
///
/// Equivalent to the idiom every Lucene 10.6.1 metadata reader writes around
/// its entries (for example `Lucene94FieldInfosFormat.java:134-246`):
///
/// ```java
/// Throwable priorE = null;
/// try { ... } catch (Throwable exception) { priorE = exception; }
/// finally { CodecUtil.checkFooter(in, priorE); }
/// ```
///
/// `result` is the outcome of the `try` block, run with
/// [`IOUtils::try_block`]: on success the footer is verified with
/// [`check_footer`] and `result` is returned; on failure, a panic included,
/// [`check_footer_with_thrown`] picks what to throw.
///
/// # Errors
///
/// The footer's error when `result` is `Ok`, else the error
/// [`check_footer_with_thrown`] chooses.
///
/// # Panics
///
/// Resumes the panic `result` holds, unless the footer is corrupt.
pub fn check_footer_after<T>(
    input: &mut dyn ChecksumIndexInput,
    result: std::result::Result<T, Thrown>,
) -> Result<T> {
    match result {
        Ok(value) => {
            check_footer(input)?;
            Ok(value)
        }
        Err(prior) => Err(check_footer_with_thrown(input, prior).rethrow()),
    }
}

/// Returns the bytes of the index header at the start of `input`.
///
/// Equivalent to `CodecUtil.readIndexHeader(IndexInput)`
/// (`CodecUtil.java:320-339`), which an `IndexOutput` copies verbatim when it
/// re-emits a header it did not write.
///
/// # Errors
///
/// Returns [`LuceneErrorKind::CorruptIndex`] when the magic does not match —
/// Java's `CorruptIndexException(String, DataInput)`, whose resource is the
/// input's `toString()` (`CodecUtil.java:323-330`) — and propagates any I/O
/// error.
pub fn read_index_header(input: &mut dyn IndexInput) -> Result<Vec<u8>> {
    input.seek(0)?;
    let actual_header = read_be_int(input)?;
    if actual_header != CODEC_MAGIC {
        return Err(LuceneError::corrupt_index(
            format!(
                "codec header mismatch: actual header={actual_header} vs expected header={CODEC_MAGIC}"
            ),
            input.to_java_string(),
        ));
    }
    let codec = input.read_string()?;
    read_be_int(input)?;
    let pos = input.file_pointer()? + ID_LENGTH as i64;
    input.seek(pos)?;
    let suffix_length = input.read_byte()? as usize;
    let len = header_length(&codec) as usize + ID_LENGTH + 1 + suffix_length;
    let mut bytes = vec![0u8; len];
    input.seek(0)?;
    input.read_bytes(Some(&mut bytes), 0, len)?;
    Ok(bytes)
}

/// Returns the bytes of the footer at the end of `input`, having validated it.
///
/// Equivalent to `CodecUtil.readFooter(IndexInput)` (`CodecUtil.java:345-360`).
///
/// # Errors
///
/// Returns [`LuceneErrorKind::CorruptIndex`] when the file is too short to hold a
/// footer or the footer is not valid — Java's `CorruptIndexException(String,
/// DataInput)`, whose resource is the input's `toString()` — and propagates
/// any I/O error.
pub fn read_footer(input: &mut dyn IndexInput) -> Result<Vec<u8>> {
    if input.length() < footer_length() as i64 {
        // `CodecUtil.java:346-352`: Java prints `footerLength==`.
        return Err(LuceneError::corrupt_index(
            format!(
                "misplaced codec footer (file truncated?): length={} but footerLength=={}",
                input.length(),
                footer_length()
            ),
            input.to_java_string(),
        ));
    }
    input.seek(input.length() - footer_length() as i64)?;
    validate_footer(input)?;
    input.seek(input.length() - footer_length() as i64)?;
    let len = footer_length() as usize;
    let mut bytes = vec![0u8; len];
    input.read_bytes(Some(&mut bytes), 0, len)?;
    Ok(bytes)
}

/// Returns the checksum stored in the footer without validating it.
///
/// Equivalent to `CodecUtil.retrieveChecksum(IndexInput)`
/// (`CodecUtil.java:525-537`).
///
/// # Errors
///
/// Returns [`LuceneErrorKind::CorruptIndex`], naming the input as its resource,
/// when the file is too short to hold a footer or the footer is not valid, and
/// propagates any I/O error.
pub fn retrieve_checksum(input: &mut dyn IndexInput) -> Result<i64> {
    if input.length() < footer_length() as i64 {
        // `CodecUtil.java:526-532`: Java prints `footerLength==`.
        return Err(LuceneError::corrupt_index(
            format!(
                "misplaced codec footer (file truncated?): length={} but footerLength=={}",
                input.length(),
                footer_length()
            ),
            input.to_java_string(),
        ));
    }
    input.seek(input.length() - footer_length() as i64)?;
    validate_footer(input)?;
    read_crc(input)
}

/// Returns the checksum stored in the footer, verifying the file length first.
///
/// Equivalent to `CodecUtil.retrieveChecksum(IndexInput, long)`
/// (`CodecUtil.java:545-558`).
///
/// # Errors
///
/// Returns [`LuceneErrorKind::IllegalArgument`] when `expected_length` is below the
/// footer length, [`LuceneErrorKind::CorruptIndex`], naming the input as its
/// resource, when the file is not `expected_length` bytes long, and whatever
/// [`retrieve_checksum`] returns.
pub fn retrieve_checksum_expected_length(
    input: &mut dyn IndexInput,
    expected_length: i64,
) -> Result<i64> {
    if expected_length < footer_length() as i64 {
        return Err(LuceneError::illegal_argument(
            "expectedLength cannot be less than the footer length".to_string(),
        ));
    }
    // `CodecUtil.java:549-554`: Java prints `expectedLength==`.
    if input.length() < expected_length {
        return Err(LuceneError::corrupt_index(
            format!(
                "truncated file: length={} but expectedLength=={}",
                input.length(),
                expected_length
            ),
            input.to_java_string(),
        ));
    }
    if input.length() > expected_length {
        return Err(LuceneError::corrupt_index(
            format!(
                "file too long: length={} but expectedLength=={}",
                input.length(),
                expected_length
            ),
            input.to_java_string(),
        ));
    }
    retrieve_checksum(input)
}

/// Clones `input`, reads all bytes, and validates the footer checksum.
///
/// Equivalent to `CodecUtil.checksumEntireFile` (`CodecUtil.java:606-621`).
///
/// # Errors
///
/// Returns [`LuceneErrorKind::CorruptIndex`] when the file is too short to hold a
/// footer — naming `input` itself, not its clone, as Java does — or when the
/// footer or the checksum is not valid, and propagates any I/O error.
pub fn checksum_entire_file(input: &mut dyn IndexInput) -> Result<i64> {
    checksum_entire_file_shared(input)
}

/// [`checksum_entire_file`] over an input the caller only shares (an input
/// held behind an `Arc`): Java's `checksumEntireFile` reads a clone, never
/// `input` itself, so a shared reference is all it needs.
///
/// # Errors
///
/// As [`checksum_entire_file`].
pub fn checksum_entire_file_shared(input: &dyn IndexInput) -> Result<i64> {
    let mut clone = input.clone_input()?;
    clone.seek(0)?;
    let mut checksum_input = BufferedChecksumIndexInput::new(clone);
    debug_assert!(checksum_input.file_pointer()? == 0);
    if checksum_input.length() < footer_length() as i64 {
        // `CodecUtil.java:611-617`: Java prints `footerLength==`.
        return Err(LuceneError::corrupt_index(
            format!(
                "misplaced codec footer (file truncated?): length={} but footerLength=={}",
                checksum_input.length(),
                footer_length()
            ),
            input.to_java_string(),
        ));
    }
    let target = checksum_input.length() - footer_length() as i64;
    ChecksumIndexInput::seek(&mut checksum_input, target)?;
    check_footer(&mut checksum_input)
}

/// Equivalent to the private `CodecUtil.validateFooter(IndexInput)`
/// (`CodecUtil.java:560-598`): every failure is a
/// `CorruptIndexException(String, DataInput)` naming the input.
fn validate_footer(input: &mut dyn IndexInput) -> Result<()> {
    let remaining = input.length() - input.file_pointer()?;
    let expected = footer_length() as i64;
    if remaining < expected {
        return Err(LuceneError::corrupt_index(
            format!(
                "misplaced codec footer (file truncated?): remaining={}, expected={}, fp={}",
                remaining,
                expected,
                input.file_pointer()?
            ),
            input.to_java_string(),
        ));
    }
    if remaining > expected {
        return Err(LuceneError::corrupt_index(
            format!(
                "misplaced codec footer (file extended?): remaining={}, expected={}, fp={}",
                remaining,
                expected,
                input.file_pointer()?
            ),
            input.to_java_string(),
        ));
    }

    let magic = read_be_int(input)?;
    if magic != FOOTER_MAGIC {
        return Err(LuceneError::corrupt_index(
            format!(
                "codec footer mismatch (file truncated?): actual footer={} vs expected footer={}",
                magic, FOOTER_MAGIC
            ),
            input.to_java_string(),
        ));
    }

    let algorithm_id = read_be_int(input)?;
    if algorithm_id != 0 {
        return Err(LuceneError::corrupt_index(
            format!(
                "codec footer mismatch: unknown algorithmID: {}",
                algorithm_id
            ),
            input.to_java_string(),
        ));
    }

    Ok(())
}

/// Equivalent to the package-private `CodecUtil.readCRC(IndexInput)`
/// (`CodecUtil.java:629-635`): a value with any of its upper 32 bits set is a
/// `CorruptIndexException(String, DataInput)` naming the input. `pub` here,
/// as tests outside the crate call it the way Java's same-package tests do.
pub fn read_crc(input: &mut dyn DataInput) -> Result<i64> {
    let value = read_be_long(input)?;
    if (value as u64) > 0xFFFFFFFFu64 {
        return Err(LuceneError::corrupt_index(
            format!("Illegal CRC-32 checksum: {}", value),
            input.to_java_string(),
        ));
    }
    Ok(value)
}

/// Writes the CRC-32 of `out` as a big-endian long, refusing a checksum with
/// any of its upper 32 bits set.
///
/// Equivalent to the package-private `CodecUtil.writeCRC(IndexOutput)`
/// (`CodecUtil.java:643-650`): an `IllegalStateException` naming the output.
/// `pub` here, as tests outside the crate call it the way Java's
/// same-package tests do.
pub fn write_crc(out: &mut dyn IndexOutput) -> Result<()> {
    let value = out.checksum()?;
    if (value as u64) > 0xFFFFFFFFu64 {
        return Err(LuceneError::illegal_state(format!(
            "Illegal CRC-32 checksum: {} (resource={})",
            value,
            out.resource_description()
        )));
    }
    write_be_long(out, value)
}

// -----------------------------------------------------------------------------
// Big-endian primitive helpers
// -----------------------------------------------------------------------------

/// Writes a big-endian `i32`.
///
/// Equivalent to `CodecUtil.writeBEInt`.
pub fn write_be_int(out: &mut dyn DataOutput, i: i32) -> Result<()> {
    out.write_byte((i >> 24) as u8)?;
    out.write_byte((i >> 16) as u8)?;
    out.write_byte((i >> 8) as u8)?;
    out.write_byte(i as u8)?;
    Ok(())
}

/// Writes a big-endian `i64`.
///
/// Equivalent to `CodecUtil.writeBELong`.
pub fn write_be_long(out: &mut dyn DataOutput, l: i64) -> Result<()> {
    write_be_int(out, (l >> 32) as i32)?;
    write_be_int(out, l as i32)?;
    Ok(())
}

/// Reads a big-endian `i32`.
///
/// Equivalent to `CodecUtil.readBEInt`.
pub fn read_be_int(input: &mut dyn DataInput) -> Result<i32> {
    let b1 = input.read_byte()? as i32;
    let b2 = input.read_byte()? as i32;
    let b3 = input.read_byte()? as i32;
    let b4 = input.read_byte()? as i32;
    Ok((b1 << 24) | (b2 << 16) | (b3 << 8) | b4)
}

/// Reads a big-endian `i64`.
///
/// Equivalent to `CodecUtil.readBELong`.
pub fn read_be_long(input: &mut dyn DataInput) -> Result<i64> {
    let high = read_be_int(input)? as i64;
    let low = read_be_int(input)? as i64;
    Ok((high << 32) | (low & 0xFFFFFFFFi64))
}

// -----------------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        BufferedChecksumIndexInput, ByteArrayDataInput, MockIndexInput, MockIndexOutput,
    };

    // Minimal base64 decoder/encoder so the unit tests have no extra dependencies.
    mod base64 {
        pub fn decode(input: &str) -> Option<Vec<u8>> {
            let mut output = Vec::with_capacity(input.len() * 3 / 4);
            let mut buf = 0u32;
            let mut bits = 0u32;
            let mut padding_seen = false;

            for ch in input.bytes() {
                if ch == b'=' {
                    padding_seen = true;
                    continue;
                }
                if padding_seen {
                    return None;
                }
                let value = match ch {
                    b'A'..=b'Z' => ch - b'A',
                    b'a'..=b'z' => ch - b'a' + 26,
                    b'0'..=b'9' => ch - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    _ => return None,
                } as u32;
                buf = (buf << 6) | value;
                bits += 6;
                if bits >= 8 {
                    bits -= 8;
                    output.push(((buf >> bits) & 0xFF) as u8);
                }
            }
            Some(output)
        }

        pub fn encode(input: &[u8]) -> String {
            const ALPHABET: &[u8] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut output = String::with_capacity(input.len().div_ceil(3) * 4);
            let (chunks, rem) = input.as_chunks::<3>();
            for chunk in chunks {
                let n = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
                output.push(ALPHABET[((n >> 18) & 0x3F) as usize] as char);
                output.push(ALPHABET[((n >> 12) & 0x3F) as usize] as char);
                output.push(ALPHABET[((n >> 6) & 0x3F) as usize] as char);
                output.push(ALPHABET[(n & 0x3F) as usize] as char);
            }
            match rem.len() {
                0 => {}
                1 => {
                    let n = (rem[0] as u32) << 16;
                    output.push(ALPHABET[((n >> 18) & 0x3F) as usize] as char);
                    output.push(ALPHABET[((n >> 12) & 0x3F) as usize] as char);
                    output.push('=');
                    output.push('=');
                }
                2 => {
                    let n = ((rem[0] as u32) << 16) | ((rem[1] as u32) << 8);
                    output.push(ALPHABET[((n >> 18) & 0x3F) as usize] as char);
                    output.push(ALPHABET[((n >> 12) & 0x3F) as usize] as char);
                    output.push(ALPHABET[((n >> 6) & 0x3F) as usize] as char);
                    output.push('=');
                }
                _ => unreachable!(),
            }
            output
        }

        #[test]
        fn round_trip() {
            assert_eq!(decode(""), Some(vec![]));
            assert_eq!(decode("QQ=="), Some(vec![b'A']));
            assert_eq!(decode("QUI="), Some(vec![b'A', b'B']));
            assert_eq!(decode("QUJD"), Some(vec![b'A', b'B', b'C']));
            assert_eq!(encode(b"Man"), "TWFu");
            assert_eq!(encode(b"M"), "TQ==");
            assert_eq!(encode(b"Ma"), "TWE=");
        }
    }

    #[test]
    fn constants_match_lucene() {
        assert_eq!(CODEC_MAGIC, 0x3fd76c17);
        assert_eq!(FOOTER_MAGIC, !0x3fd76c17);
        assert_eq!(footer_length(), 16);
    }

    #[test]
    fn write_and_check_header_round_trip() {
        let mut out = MockIndexOutput::new("test", "test.bin");
        write_header(&mut out, "TestCodec", 5).unwrap();
        let bytes = out.into_inner();

        let mut input = ByteArrayDataInput::new(&bytes);
        let version = check_header(&mut input, "TestCodec", 4, 6).unwrap();
        assert_eq!(version, 5);
    }

    #[test]
    fn header_rejects_bad_magic() {
        let mut bytes = vec![0u8; 4];
        bytes.copy_from_slice(&0i32.to_be_bytes());
        let mut input = ByteArrayDataInput::new(&bytes);
        let err = check_header(&mut input, "TestCodec", 1, 1).unwrap_err();
        assert!(matches!(&err.kind, LuceneErrorKind::CorruptIndex { .. }));
        assert!(err.to_string().contains("codec header mismatch"));
    }

    /// `CorruptIndexException(String, DataInput)` names the input:
    /// `Objects.toString(in)`, which for a `ByteArrayDataInput` is
    /// `Object.toString()` (`CodecUtil.java:204-207`).
    #[test]
    fn header_rejects_wrong_codec() {
        let mut out = MockIndexOutput::new("test", "test.bin");
        write_header(&mut out, "RightCodec", 5).unwrap();
        let bytes = out.into_inner();

        let mut input = ByteArrayDataInput::new(&bytes);
        let err = check_header(&mut input, "WrongCodec", 1, 10).unwrap_err();
        let LuceneErrorKind::CorruptIndex { message, .. } = &err.kind else {
            panic!("{err:?}");
        };
        assert!(
            message.starts_with(
                "codec mismatch: actual codec=RightCodec vs expected codec=WrongCodec \
                 (resource=org.apache.lucene.store.ByteArrayDataInput@"
            ),
            "{message}"
        );
    }

    /// `IndexFormatTooOldException(in, version, min, max)` and
    /// `IndexFormatTooNewException(in, version, min, max)`
    /// (`CodecUtil.java:209-215`), with the input as resource.
    #[test]
    fn header_rejects_version_out_of_range() {
        let mut out = MockIndexOutput::new("test", "test.bin");
        write_header(&mut out, "TestCodec", 5).unwrap();
        let bytes = out.into_inner();

        let mut input = ByteArrayDataInput::new(&bytes);
        let err = check_header(&mut input, "TestCodec", 6, 10).unwrap_err();
        assert!(
            matches!(&err.kind, LuceneErrorKind::IndexFormatTooOld { .. }),
            "{err:?}"
        );
        assert_eq!(
            (
                err.version(),
                err.min_version(),
                err.max_version(),
                err.reason()
            ),
            (Some(5), Some(6), Some(10), None)
        );
        assert!(err
            .resource_description()
            .unwrap()
            .starts_with("org.apache.lucene.store.ByteArrayDataInput@"));

        let mut input = ByteArrayDataInput::new(&bytes);
        let err = check_header(&mut input, "TestCodec", 1, 4).unwrap_err();
        assert!(
            matches!(&err.kind, LuceneErrorKind::IndexFormatTooNew { .. }),
            "{err:?}"
        );
        assert_eq!(
            (err.version(), err.min_version(), err.max_version()),
            (Some(5), Some(1), Some(4))
        );
        assert!(err
            .resource_description()
            .unwrap()
            .starts_with("org.apache.lucene.store.ByteArrayDataInput@"));
    }

    #[test]
    fn write_and_check_footer_round_trip() {
        let mut out = MockIndexOutput::new("test", "test.bin");
        write_header(&mut out, "FootCodec", 1).unwrap();
        out.write_v_int(12345).unwrap();
        out.write_string("payload").unwrap();
        write_footer(&mut out).unwrap();
        let bytes = out.into_inner();

        // CRC-32 of the whole file except the trailing long.
        let mut expected = crate::store::BufferedChecksum::new();
        expected.update_bytes(&bytes, 0, bytes.len() - 8).unwrap();

        let input = MockIndexInput::new(bytes, "test.bin");
        let mut checksum_input = BufferedChecksumIndexInput::new(Box::new(input));
        // Skip the payload so the footer is next.
        let data_end = checksum_input.length() - footer_length() as i64;
        ChecksumIndexInput::seek(&mut checksum_input, data_end).unwrap();
        let actual = check_footer(&mut checksum_input).unwrap();

        assert_eq!(actual, expected.get_value());
    }

    /// `CodecUtil.checkFooter(in, priorException)` (`CodecUtil.java:470-516`):
    /// a passing checksum rethrows the prior exception itself, of its own
    /// type; a corrupt footer or an unreachable one is thrown as the
    /// `CorruptIndexException`, whose message is Java's: the prior exception
    /// is only suppressed into it, which never reaches `getMessage()`.
    #[test]
    fn check_footer_with_prior_rethrows_the_prior_unless_the_footer_is_corrupt() {
        fn file() -> Vec<u8> {
            let mut out = MockIndexOutput::new("test", "test.bin");
            write_header(&mut out, "FootCodec", 1).unwrap();
            out.write_bytes(&[1, 2, 3, 4], 0, 4).unwrap();
            write_footer(&mut out).unwrap();
            out.into_inner()
        }
        let prior = || LuceneError::illegal_argument("bad entry".to_string());

        // Checksum passes: the prior error, unchanged.
        let mut input = BufferedChecksumIndexInput::new(Box::new(MockIndexInput::new(file(), "t")));
        input.read_int().unwrap();
        let err = check_footer_with_prior(&mut input, prior());
        assert!(
            matches!(&err.kind, LuceneErrorKind::IllegalArgument { message: m, .. } if m == "bad entry"),
            "{err:?}"
        );

        // Corrupt checksum: the corruption, its message Java's alone.
        let mut bytes = file();
        let last = bytes.len() - 1;
        bytes[last] = bytes[last].wrapping_add(1);
        let mut input = BufferedChecksumIndexInput::new(Box::new(MockIndexInput::new(bytes, "t")));
        let err = check_footer_with_prior(&mut input, prior());
        match &err {
            __lerr if let LuceneErrorKind::CorruptIndex { message: m, .. } = &__lerr.kind => {
                assert!(m.starts_with("checksum failed"), "{m}");
                assert!(!m.contains("bad entry"), "{m}");
            }
            other => panic!("expected the corruption, got {other:?}"),
        }

        // Footer already consumed: checksum status indeterminate.
        let bytes = file();
        let len = bytes.len();
        let mut input = BufferedChecksumIndexInput::new(Box::new(MockIndexInput::new(bytes, "t")));
        let mut skip = vec![0u8; len - 8];
        input.read_bytes(Some(&mut skip), 0, len - 8).unwrap();
        let err = check_footer_with_prior(&mut input, prior());
        match &err {
            __lerr if let LuceneErrorKind::CorruptIndex { message: m, .. } = &__lerr.kind => {
                assert_eq!(
                    m,
                    &format!(
                        "checksum status indeterminate: remaining=8; please run checkindex \
                         for more details (resource={})",
                        input.resource_description()
                    )
                );
            }
            other => panic!("expected the corruption, got {other:?}"),
        }
    }

    /// `CodecUtil.checkFooter(in, priorE)` runs whatever the entries threw: after
    /// a panic, a corrupt footer is thrown in its place with the panic
    /// suppressed into it, and a passing checksum gives the panic back, whose
    /// payload takes the status when it is a [`LuceneError`].
    #[test]
    fn check_footer_after_a_panic_checks_the_footer() {
        fn input(corrupt: bool) -> BufferedChecksumIndexInput {
            let mut out = MockIndexOutput::new("test", "test.bin");
            write_header(&mut out, "FootCodec", 1).unwrap();
            write_footer(&mut out).unwrap();
            let mut bytes = out.into_inner();
            if corrupt {
                *bytes.last_mut().unwrap() ^= 1;
            }
            BufferedChecksumIndexInput::new(Box::new(MockIndexInput::new(bytes, "t")))
        }
        fn after(corrupt: bool, body: fn() -> Result<()>) -> std::result::Result<(), Thrown> {
            let mut input = input(corrupt);
            IOUtils::try_block(|| check_footer_after(&mut input, IOUtils::try_block(body)))
        }
        fn text() -> Result<()> {
            panic!("java.lang.RuntimeException: bad entry")
        }
        fn payload() -> Result<()> {
            std::panic::panic_any(LuceneError::illegal_state("bad entry"))
        }

        for body in [text, payload] {
            let Err(Thrown::Error(corruption)) = after(true, body) else {
                panic!("the corruption replaces the panic");
            };
            assert!(
                corruption.to_string().contains("checksum failed"),
                "{corruption}"
            );
            let suppressed = corruption.get_suppressed();
            assert_eq!(suppressed.len(), 1);
            assert!(suppressed[0].to_string().contains("bad entry"));
        }

        let Err(Thrown::Panic(panic)) = after(false, text) else {
            panic!("the panic is resumed");
        };
        assert_eq!(
            panic.downcast_ref::<&str>(),
            Some(&"java.lang.RuntimeException: bad entry")
        );
        let Err(Thrown::Panic(panic)) = after(false, payload) else {
            panic!("the panic is resumed");
        };
        let error = panic.downcast_ref::<LuceneError>().unwrap();
        assert!(
            error.get_suppressed()[0]
                .to_string()
                .contains("checksum passed"),
            "{error:?}"
        );
    }

    /// `catch (Throwable t)` (`CodecUtil.java:509-511`) catches an unchecked
    /// throwable the input raises — the test framework's closed input throws
    /// `RuntimeException("Abusing closed IndexInput!")` from `length()` — and
    /// rethrows the prior exception with the "unexpected exception" note.
    /// Here the throwable is a panic, the port's unchecked throwable; before
    /// the catch it escaped (TestIndexWriter.testThreadInterruptDeadlock, an
    /// interrupted `metaIn.close()` in the stored-fields reader).
    #[test]
    fn check_footer_with_prior_catches_an_unchecked_throwable_from_the_input() {
        #[derive(Debug)]
        struct ClosedInput;
        impl crate::store::DataInput for ClosedInput {
            fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
                std::borrow::Cow::Borrowed("closed")
            }
            fn skip_bytes(&mut self, _num_bytes: i64) -> Result<()> {
                panic!("Abusing closed IndexInput!")
            }
            fn read_byte(&mut self) -> Result<u8> {
                panic!("Abusing closed IndexInput!")
            }
            fn read_bytes(&mut self, _b: Option<&mut [u8]>, _o: usize, _l: usize) -> Result<()> {
                panic!("Abusing closed IndexInput!")
            }
        }
        impl IndexInput for ClosedInput {
            fn close(&mut self) -> Result<()> {
                Ok(())
            }
            fn file_pointer(&self) -> Result<i64> {
                panic!("Abusing closed IndexInput!")
            }
            fn length(&self) -> i64 {
                panic!("Abusing closed IndexInput!")
            }
            fn seek(&mut self, _pos: i64) -> Result<()> {
                panic!("Abusing closed IndexInput!")
            }
            fn slice(&self, _d: &str, _o: i64, _l: i64) -> Result<Box<dyn IndexInput>> {
                panic!("Abusing closed IndexInput!")
            }
            fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
                panic!("Abusing closed IndexInput!")
            }
            fn resource_description(&self) -> &str {
                "closed"
            }
        }
        let mut input = BufferedChecksumIndexInput::new(Box::new(ClosedInput));
        let prior = LuceneError::thread_interrupted(crate::util::concurrent::InterruptedException);
        let err = check_footer_with_prior(&mut input, prior);
        assert!(
            matches!(err.kind(), LuceneErrorKind::ThreadInterrupted(_)),
            "the prior exception is rethrown: {err:?}"
        );
        assert!(
            err.get_suppressed().iter().any(|s| s
                .to_string()
                .contains("checksum status indeterminate: unexpected exception")),
            "{err:?}"
        );
    }

    #[test]
    fn footer_rejects_bad_magic() {
        let mut out = MockIndexOutput::new("test", "test.bin");
        write_header(&mut out, "FootCodec", 1).unwrap();
        write_footer(&mut out).unwrap();
        let mut bytes = out.into_inner();

        // Corrupt the footer magic (last 16 bytes: 4 magic + 4 alg + 8 crc).
        let footer_start = bytes.len() - 16;
        bytes[footer_start] = 0x00;

        let input = MockIndexInput::new(bytes, "test.bin");
        let mut checksum_input = BufferedChecksumIndexInput::new(Box::new(input));
        let footer_start = checksum_input.length() - footer_length() as i64;
        ChecksumIndexInput::seek(&mut checksum_input, footer_start).unwrap();
        let err = check_footer(&mut checksum_input).unwrap_err();
        assert!(matches!(&err.kind, LuceneErrorKind::CorruptIndex { .. }));
        assert!(err.to_string().contains("codec footer mismatch"));
    }

    #[test]
    fn footer_rejects_bad_checksum() {
        let mut out = MockIndexOutput::new("test", "test.bin");
        write_header(&mut out, "FootCodec", 1).unwrap();
        write_footer(&mut out).unwrap();
        let mut bytes = out.into_inner();

        // Corrupt the CRC (last 8 bytes).
        let crc_start = bytes.len() - 8;
        bytes[crc_start] = bytes[crc_start].wrapping_add(1);

        let input = MockIndexInput::new(bytes, "test.bin");
        let mut checksum_input = BufferedChecksumIndexInput::new(Box::new(input));
        let footer_start = checksum_input.length() - footer_length() as i64;
        ChecksumIndexInput::seek(&mut checksum_input, footer_start).unwrap();
        let err = check_footer(&mut checksum_input).unwrap_err();
        assert!(matches!(&err.kind, LuceneErrorKind::CorruptIndex { .. }));
    }

    #[test]
    fn retrieve_checksum_matches_java_fixture() {
        let bytes =
            base64::decode("P9dsFw9SdWNlbmVDb2RlY1V0aWwAAAAquWAHcGF5bG9hZMAok+gAAAAAAAAAAKxoMEk=")
                .expect("embedded base64 is valid");
        let mut input = MockIndexInput::new(bytes, "codecutil.bin");
        let crc = retrieve_checksum(&mut input).unwrap();
        assert_eq!(crc, 0xac683049i64);
    }

    #[test]
    fn checksum_entire_file_matches_java_fixture() {
        let bytes =
            base64::decode("P9dsFw9SdWNlbmVDb2RlY1V0aWwAAAAquWAHcGF5bG9hZMAok+gAAAAAAAAAAKxoMEk=")
                .expect("embedded base64 is valid");
        let mut input = MockIndexInput::new(bytes.clone(), "codecutil.bin");
        let crc = checksum_entire_file(&mut input).unwrap();
        assert_eq!(crc, 0xac683049i64);
    }

    #[test]
    fn index_header_round_trip() {
        let mut out = MockIndexOutput::new("test", "idx.bin");
        let id: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        write_index_header(&mut out, "RuceneIdx", 7, &id, "_0").unwrap();
        out.write_byte(0x99).unwrap();
        write_footer(&mut out).unwrap();
        let bytes = out.into_inner();

        let expected_b64 =
            "P9dsFwlSdWNlbmVJZHgAAAAHAAECAwQFBgcICQoLDA0ODwJfMJnAKJPoAAAAAAAAAAA7uEXh";
        assert_eq!(base64::encode(&bytes), expected_b64);

        let mut input = ByteArrayDataInput::new(&bytes);
        let version = check_index_header(&mut input, "RuceneIdx", 7, 7, &id, "_0").unwrap();
        assert_eq!(version, 7);
        assert_eq!(input.read_byte().unwrap(), 0x99);
    }

    #[test]
    fn big_endian_helpers_round_trip() {
        let mut out = MockIndexOutput::new("test", "be.bin");
        write_be_int(&mut out, 0x12345678).unwrap();
        write_be_long(&mut out, 0x123456789ABCDEF0i64).unwrap();
        let bytes = out.into_inner();

        let mut input = ByteArrayDataInput::new(&bytes);
        assert_eq!(read_be_int(&mut input).unwrap(), 0x12345678);
        assert_eq!(read_be_long(&mut input).unwrap(), 0x123456789ABCDEF0i64);
    }

    #[test]
    fn codec_name_validation() {
        let mut out = MockIndexOutput::new("test", "test.bin");
        let err = write_header(&mut out, "Bad\u{00E9}Codec", 1).unwrap_err();
        assert!(matches!(&err.kind, LuceneErrorKind::IllegalArgument { .. }));

        let mut out = MockIndexOutput::new("test", "test.bin");
        let long = "a".repeat(128);
        let err = write_header(&mut out, &long, 1).unwrap_err();
        assert!(matches!(&err.kind, LuceneErrorKind::IllegalArgument { .. }));
    }
}
