//! Port of `lucene/core/src/test/org/apache/lucene/index/TestCheckIndex.java`.
//!
//! `TestCheckIndex extends BaseTestCheckIndex`: `setUp()` opens `directory =
//! newDirectory()` after `super.setUp()`, `tearDown()` closes it before
//! `super.tearDown()`; `testDeletedDocs`, `testChecksumsOnly`,
//! `testChecksumsOnlyVerbose` and `testObtainsLock` call the inherited
//! methods of the same name on it. This is the class's only binding (it was
//! bound in `base_test_check_index_suites.rs` with the four wrappers alone).

use rucene::util::atomic_ref_cell::AtomicRefCell;
use std::sync::Arc;

use randomizedtesting::jdk::reflect::{Class, Constructor, Method};
use randomizedtesting::junit::Assert;
use rucene::analysis::tokenattributes::PayloadAttribute;
use rucene::analysis::TokenStream;
use rucene::document::{
    BinaryDocValuesField, BinaryPoint, Document, Field, FieldType, KnnFloatVectorField,
    NumericDocValuesField, NumericValue, Store, StoredField, StringField, TextField,
};
use rucene::error::{LuceneError, LuceneErrorKind, Result};
use rucene::index::check_index::{self, CheckIndex, Level};
use rucene::index::index_commit::IndexCommit;
use rucene::index::index_deletion_policy::IndexDeletionPolicy;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::{NoMergePolicy, SoftDeletesRetentionMergePolicy};
use rucene::index::terms::Term;
use rucene::index::{directory_reader, BinaryDocValues, SegmentInfos};
use rucene::search::match_all_docs_query::MatchAllDocsQuery;
use rucene::search::sort::{Sort, SortField, SortFieldType};
use rucene::search::Query;
use rucene::store::{
    DataInput, Directory, FilterIndexInput, IndexInput, DEFAULT_IO_CONTEXT, READONCE_IO_CONTEXT,
};
use rucene::util::vector_util;
use rucene::util::{ByteArrayPrintStream, BytesRef, NumericUtils};
use rucene_test_framework::analysis::{CannedTokenStream, Token};
use rucene_test_framework::index::asserting_leaf_reader::AssertingBinaryDocValues;
use rucene_test_framework::index::base_index_file_format_test_case::rethrow;
use rucene_test_framework::index::base_test_check_index;
use rucene_test_framework::util::java_exceptions::{expect_throws, is_instance, java_throwable};
use rucene_test_framework::util::lucene_test_case::TestDirectory;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

use crate::core_support::{assert_equals, assert_equals_msg, random, IAE};
use crate::doc_values_updates_support::HookedDirectory;
use crate::support::{npe, set_check_index_on_close};

/// The instance of `TestCheckIndex`: its `directory` field.
#[derive(Default)]
struct CheckIndexInstance {
    directory: Option<TestDirectory>,
}

impl CheckIndexInstance {
    /// `directory`, as the inherited methods take it.
    fn directory(&self) -> Arc<dyn Directory> {
        self.directory
            .as_ref()
            .expect("setUp opened the directory")
            .as_directory()
    }
}

/// A wrapper test: `public void <name>() throws IOException { <name>(directory); }`.
fn wrapper(name: &str, body: fn(Arc<dyn Directory>) -> Result<()>) -> Method {
    Method::new(name)
        .throws(&["java.io.IOException"])
        .body(move |inst: &mut CheckIndexInstance| {
            body(inst.directory()).unwrap_or_else(|e| rethrow(e))
        })
}

/// A test of the class's own that does not read `directory`.
fn own(name: &str, body: fn() -> Result<()>) -> Method {
    Method::new(name)
        .throws(&["java.lang.Exception"])
        .body(move |_inst: &mut CheckIndexInstance| body().unwrap_or_else(|e| rethrow(e)))
}

/// `setUp()`: `super.setUp(); directory = newDirectory();`.
fn set_up(inst: &mut CheckIndexInstance) {
    LuceneTestCase::super_set_up();
    inst.directory = Some(LuceneTestCase::new_directory());
}

/// `tearDown()`: `directory.close(); super.tearDown();`.
fn tear_down(inst: &mut CheckIndexInstance) {
    if let Some(directory) = inst.directory.take() {
        directory.close().unwrap_or_else(|e| rethrow(e));
    }
    LuceneTestCase::super_tear_down();
}

/// `TestCheckIndex`.
pub fn class_def() -> Arc<Class> {
    Class::builder("org.apache.lucene.index.TestCheckIndex")
        .extends(&base_test_check_index::class())
        .constructor(Constructor::no_args(CheckIndexInstance::default))
        .method(
            Method::new("setUp")
                .throws(&["java.lang.Exception"])
                .body(set_up),
        )
        .method(
            Method::new("tearDown")
                .throws(&["java.lang.Exception"])
                .body(tear_down),
        )
        .method(wrapper(
            "testDeletedDocs",
            base_test_check_index::test_deleted_docs,
        ))
        .method(wrapper(
            "testChecksumsOnly",
            base_test_check_index::test_checksums_only,
        ))
        .method(wrapper(
            "testChecksumsOnlyVerbose",
            base_test_check_index::test_checksums_only_verbose,
        ))
        .method(wrapper(
            "testObtainsLock",
            base_test_check_index::test_obtains_lock,
        ))
        .method(own("testCheckIndexAllValid", test_check_index_all_valid))
        .method(own(
            "testInvalidThreadCountArgument",
            test_invalid_thread_count_argument,
        ))
        .method(own(
            "testPriorBrokenCommitPoint",
            test_prior_broken_commit_point,
        ))
        .method(own(
            "testCorruptSegmentInfoNamesTheSegment",
            test_corrupt_segment_info_names_the_segment,
        ))
        .method(own(
            "testSegmentInfoIOExceptionDoesNotThrowCorruptionException",
            test_segment_info_io_exception_does_not_throw_corruption_exception,
        ))
        .build()
}

/// The cases of an unreadable `.si` that `TestCheckIndex` leaves out: a flipped
/// bit, and the exact `CheckIndex` messages for the latest and an old commit.
pub fn regressions_def() -> Arc<Class> {
    crate::core_support::class(
        "org.apache.lucene.index.TestRuceneCheckIndexRegressions",
        vec![
            crate::core_support::test("testBitFlippedSegmentInfo", test_bit_flipped_segment_info),
            crate::core_support::test("testBrokenSegmentMessages", test_broken_segment_messages),
            crate::core_support::test(
                "testAssertingBulkBinaryReadsNeedAscendingDocs",
                test_asserting_bulk_binary_reads_need_ascending_docs,
            ),
        ],
    )
}

/// `new Token(text, start, end) {{ setPayload(new BytesRef(payload)); }}`.
fn token_with_payload(text: &str, start: i32, end: i32, payload: &str) -> Token {
    let mut token = Token::with_offsets(text, start, end);
    token.set_payload(Some(BytesRef::from_char_sequence(payload)));
    token
}

/// Port of `TestCheckIndex.testCheckIndexAllValid`.
fn test_check_index_all_valid() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let live_doc_count = 1 + random().next_int_bound(10);
    let config = LuceneTestCase::new_index_writer_config();
    config.set_index_sort(Sort::new_fields(vec![SortField::new_reverse(
        Some("sort_field".to_string()),
        SortFieldType::Int,
        true,
    )?])?)?;
    config.set_soft_deletes_field(Some("soft_delete".to_string()));
    // preserves soft-deletes across merges
    let inner = config.merge_policy();
    config.set_merge_policy(Some(Arc::new(SoftDeletesRetentionMergePolicy::new(
        "soft_delete",
        Arc::new(|| Arc::new(MatchAllDocsQuery::instance()) as Arc<dyn Query>),
        inner,
    ))))?;
    {
        let w = IndexWriter::new(dir.as_directory(), config)?;
        for _ in 0..live_doc_count {
            let mut doc = Document::new();

            // stored field
            doc.add(StringField::new(
                "id",
                random().next_int().to_string(),
                Store::YES,
            )?);
            doc.add(StoredField::new_string(
                "field",
                format!("value{}", TestUtil::random_simple_string(&*random())),
            )?);

            // vector
            doc.add(KnnFloatVectorField::with_euclidean(
                "v1",
                &random_vector(3)?,
            )?);
            doc.add(KnnFloatVectorField::with_euclidean(
                "v2",
                &random_vector(3)?,
            )?);

            // doc value
            doc.add(NumericDocValuesField::new("dv", random().next_long()));
            // doc value with skip index
            doc.add(NumericDocValuesField::indexed_field(
                "dv_skip",
                random().next_long(),
            ));

            // point value
            let mut point = vec![0u8; 4];
            NumericUtils::int_to_sortable_bytes(random().next_int(), &mut point, 0);
            doc.add(BinaryPoint::new("point", &[BytesRef::new(point)])?);

            // term vector
            let token1 = token_with_payload("bar", 0, 3, "pay1");
            let token2 = token_with_payload("bar", 4, 8, "pay2");
            let ft = FieldType::new_from(TextField::type_not_stored());
            ft.set_store_term_vectors(true)?;
            ft.set_store_term_vector_positions(true)?;
            ft.set_store_term_vector_payloads(true)?;
            let stream: Arc<AtomicRefCell<dyn TokenStream>> =
                Arc::new(AtomicRefCell::new(CannedTokenStream::new(vec![
                    token1, token2,
                ])));
            doc.add(Field::new_with_token_stream("termvector", stream, ft)?);

            w.add_document(&doc)?;
        }

        let mut tombstone = Document::new();
        tombstone.add(NumericDocValuesField::new("soft_delete", 1));
        w.soft_update_document(
            Term::from_text("id", "1"),
            &tombstone,
            &[Field::new_with_number(
                "soft_delete",
                NumericValue::Long(1),
                NumericDocValuesField::type_().clone(),
            )?],
        )?;
        w.force_merge(1)?;
        w.close()?;
    }

    let mut output: Vec<u8> = Vec::new();
    let status = TestUtil::check_index_with(
        dir.as_directory(),
        Level::MIN_LEVEL_FOR_INTEGRITY_CHECKS,
        true,
        true,
        Some(&mut output),
    )?;
    let output = String::from_utf8_lossy(&output).to_string();

    assert_equals(&1, &status.segment_infos.len());

    let seg_status = &status.segment_infos[0];

    // confirm live docs testing status
    let live_doc_status = seg_status.live_doc_status.as_ref().expect("liveDocStatus");
    assert_equals(&0, &live_doc_status.num_deleted);
    Assert::assert_true(output.contains("test: check live docs"));
    Assert::assert_true(live_doc_status.error.is_none());

    // confirm field infos testing status
    let field_info_status = seg_status
        .field_info_status
        .as_ref()
        .expect("fieldInfoStatus");
    assert_equals(&9, &field_info_status.tot_fields);
    Assert::assert_true(output.contains("test: field infos"));
    Assert::assert_true(field_info_status.error.is_none());

    // confirm field norm (from term vector) testing status
    let field_norm_status = seg_status
        .field_norm_status
        .as_ref()
        .expect("fieldNormStatus");
    assert_equals(&1, &field_norm_status.tot_fields);
    Assert::assert_true(output.contains("test: field norms"));
    Assert::assert_true(field_norm_status.error.is_none());

    // confirm term index testing status
    let term_index_status = seg_status
        .term_index_status
        .as_ref()
        .expect("termIndexStatus");
    Assert::assert_true(term_index_status.term_count > 0);
    Assert::assert_true(term_index_status.tot_freq > 0);
    Assert::assert_true(term_index_status.tot_pos > 0);
    Assert::assert_true(output.contains("test: terms, freq, prox"));
    Assert::assert_true(term_index_status.error.is_none());

    // confirm stored field testing status
    // add storedField from tombstone doc
    let stored_field_status = seg_status
        .stored_field_status
        .as_ref()
        .expect("storedFieldStatus");
    assert_equals(&(live_doc_count + 1), &stored_field_status.doc_count);
    assert_equals(
        &(2 * live_doc_count as i64),
        &stored_field_status.tot_fields,
    );
    Assert::assert_true(output.contains("test: stored fields"));
    Assert::assert_true(stored_field_status.error.is_none());

    // confirm term vector testing status
    let term_vector_status = seg_status
        .term_vector_status
        .as_ref()
        .expect("termVectorStatus");
    assert_equals(&live_doc_count, &term_vector_status.doc_count);
    assert_equals(&(live_doc_count as i64), &term_vector_status.tot_vectors);
    Assert::assert_true(output.contains("test: term vectors"));
    Assert::assert_true(term_vector_status.error.is_none());

    // confirm doc values testing status
    let doc_values_status = seg_status
        .doc_values_status
        .as_ref()
        .expect("docValuesStatus");
    assert_equals(&3, &doc_values_status.total_numeric_fields);
    assert_equals(&1, &doc_values_status.total_skipping_index);
    Assert::assert_true(output.contains("test: docvalues"));
    Assert::assert_true(doc_values_status.error.is_none());

    // confirm point values testing status
    let points_status = seg_status.points_status.as_ref().expect("pointsStatus");
    assert_equals(&1, &points_status.total_value_fields);
    assert_equals(&(live_doc_count as i64), &points_status.total_value_points);
    Assert::assert_true(output.contains("test: points"));
    Assert::assert_true(points_status.error.is_none());

    // confirm vector testing status
    let vector_values_status = seg_status
        .vector_values_status
        .as_ref()
        .expect("vectorValuesStatus");
    assert_equals(
        &(2 * live_doc_count as i64),
        &vector_values_status.total_vector_values,
    );
    assert_equals(&2, &vector_values_status.total_knn_vector_fields);
    Assert::assert_true(output.contains("test: vectors"));
    Assert::assert_true(vector_values_status.error.is_none());

    // confirm index sort testing status
    Assert::assert_true(output.contains("test: index sort"));
    Assert::assert_true(
        seg_status
            .index_sort_status
            .as_ref()
            .expect("indexSortStatus")
            .error
            .is_none(),
    );

    // confirm soft deletes testing status
    Assert::assert_true(output.contains("test: check soft deletes"));
    Assert::assert_true(
        seg_status
            .soft_deletes_status
            .as_ref()
            .expect("softDeletesStatus")
            .error
            .is_none(),
    );
    dir.close()
}

/// Port of `TestCheckIndex.testInvalidThreadCountArgument`.
fn test_invalid_thread_count_argument() -> Result<()> {
    let args = ["-threadCount", "0"];
    expect_throws(IAE, || check_index::parse_options(&args));
    Ok(())
}

/// `private float[] randomVector(int dim)`.
fn random_vector(dim: usize) -> Result<Vec<f32>> {
    let mut v = vec![0f32; dim];
    for i in 0..dim {
        v[i] = random().next_float();
    }
    vector_util::l2normalize(&mut v, true)?;
    Ok(v)
}

/// `private static class DeleteNothingIndexDeletionPolicy extends
/// IndexDeletionPolicy`: never deletes any commit points! Do not use in
/// production!!
#[derive(Debug)]
struct DeleteNothingIndexDeletionPolicy;

impl IndexDeletionPolicy for DeleteNothingIndexDeletionPolicy {
    fn java_class_name(&self) -> &'static str {
        "org.apache.lucene.index.TestCheckIndex$DeleteNothingIndexDeletionPolicy"
    }

    fn on_init(&self, _commits: &[Arc<dyn IndexCommit>]) -> Result<()> {
        Ok(())
    }

    fn on_commit(&self, _commits: &[Arc<dyn IndexCommit>]) -> Result<()> {
        Ok(())
    }
}

/// Port of `TestCheckIndex.testPriorBrokenCommitPoint`:
/// https://github.com/apache/lucene/issues/7820 -- when the most recent
/// commit point in the index is OK, but older commit points are broken,
/// CheckIndex fails to detect and correct that, while opening an IndexWriter
/// on the index will fail since IndexWriter loads all commit points on init.
fn test_prior_broken_commit_point() -> Result<()> {
    let dir = TestDirectory::Mock(LuceneTestCase::new_mock_directory());
    // disable this normally useful test infra feature since this test intentionally leaves broken
    // indices:
    set_check_index_on_close(&dir, false);
    let iwc = IndexWriterConfig::new();
    iwc.set_merge_policy(Some(NoMergePolicy::instance()))?
        .set_index_deletion_policy(Some(Arc::new(DeleteNothingIndexDeletionPolicy)))?;
    {
        let iw = IndexWriter::new(dir.as_directory(), iwc)?;
        // create first segment, and commit point referencing only segment 0
        let mut doc = Document::new();
        doc.add(StringField::new("id", "a".into(), Store::NO)?);
        iw.add_document(&doc)?;
        iw.commit()?;

        // NOTE: we are (illegally) relying on precise file naming here -- if Codec or IW's
        // behaviour changes, this may need fixing:
        Assert::assert_true(LuceneTestCase::slow_file_exists(
            &*dir.as_directory(),
            "_0.si",
        )?);

        // create second segment, and another commit point referencing only segment 1
        doc.add(StringField::new("id", "a".into(), Store::NO)?);
        iw.update_document(Term::from_text("id", "a"), &doc)?;
        iw.commit()?;

        // NOTE: we are (illegally) relying on precise file naming here -- if Codec or IW's
        // behaviour changes, this may need fixing:
        Assert::assert_true(LuceneTestCase::slow_file_exists(
            &*dir.as_directory(),
            "_0.si",
        )?);
        Assert::assert_true(LuceneTestCase::slow_file_exists(
            &*dir.as_directory(),
            "_1.si",
        )?);
        iw.close()?;
    }

    {
        let mut checkers = CheckIndex::new(dir.as_directory())?;
        let check_index_status = checkers.check_index()?;
        Assert::assert_true(check_index_status.clean);
        checkers.close()?;
    }

    // now corrupt segment 0, which is referenced by only the first commit point, by removing its
    // .si file (_0.si)
    dir.as_directory().delete_file("_0.si")?;

    {
        let mut checkers = CheckIndex::new(dir.as_directory())?;
        let check_index_status = checkers.check_index()?;
        Assert::assert_false(check_index_status.clean);
        checkers.close()?;
    }
    dir.close()
}

/// The two segments, `_0` and `_1`, of the unreadable-`.si` tests, one commit
/// each.
fn write_two_segments(
    dir: Arc<dyn Directory>,
    policy: Option<Arc<dyn IndexDeletionPolicy>>,
) -> Result<()> {
    let iwc = IndexWriterConfig::new();
    iwc.set_merge_policy(Some(NoMergePolicy::instance()))?;
    if policy.is_some() {
        iwc.set_index_deletion_policy(policy)?;
    }
    let iw = IndexWriter::new(dir, iwc)?;
    for seg in 0..2 {
        let mut doc = Document::new();
        doc.add(StringField::new("id", format!("d{seg}"), Store::NO)?);
        iw.add_document(&doc)?;
        iw.commit()?;
    }
    iw.close()
}

/// `private static void truncate(Directory dir, String name)`: rewrites `name`
/// keeping only its first 70% of bytes.
fn truncate(dir: &dyn Directory, name: &str) -> Result<()> {
    rewrite(dir, name, |bytes| {
        let kept = (bytes.len() as f64 * 0.7) as usize;
        bytes.truncate(kept);
    })
}

/// Rewrites `name` with the bytes `change` leaves.
fn rewrite(dir: &dyn Directory, name: &str, change: impl FnOnce(&mut Vec<u8>)) -> Result<()> {
    let mut input = dir.open_input(name, &*READONCE_IO_CONTEXT)?;
    let length = input.length() as usize;
    let mut bytes = vec![0; length];
    input.read_bytes(Some(&mut bytes), 0, length)?;
    input.close()?;
    change(&mut bytes);
    dir.delete_file(name)?;
    let mut out = dir.create_output(name, &*DEFAULT_IO_CONTEXT)?;
    out.write_bytes(&bytes, 0, bytes.len())?;
    out.close()
}

/// `SegmentInfos.readCommit(dir, SegmentInfos.getLastCommitSegmentsFileName(dir), 0)`,
/// which must fail.
fn read_last_commit_error(dir: &Arc<dyn Directory>) -> Result<LuceneError> {
    let name = SegmentInfos::get_last_commit_segments_file_name_dir(&**dir)?
        .unwrap_or_else(|| npe("getLastCommitSegmentsFileName"));
    match SegmentInfos::read_commit_with_min_version(Arc::clone(dir), &name, 0) {
        Ok(_) => Assert::fail("the commit must not be readable"),
        Err(e) => Ok(e),
    }
}

/// `e.getCause()`, dereferenced.
fn cause_of(e: &LuceneError) -> &LuceneError {
    match e.kind() {
        LuceneErrorKind::CorruptIndex { cause: Some(c), .. } => c,
        _ => npe("e.getCause()"),
    }
}

/// Runs `CheckIndex` over `dir`; its status and its output.
fn check_with_output(dir: &Arc<dyn Directory>) -> Result<(check_index::Status, String)> {
    let out = ByteArrayPrintStream::new();
    let mut checker = CheckIndex::new(Arc::clone(dir))?;
    checker.set_info_stream_verbose(Some(Arc::new(out.clone())), false);
    let status = checker.check_index()?;
    checker.close()?;
    Ok((status, out.to_string_utf8()))
}

/// Port of `TestCheckIndex.testCorruptSegmentInfoNamesTheSegment`.
fn test_corrupt_segment_info_names_the_segment() -> Result<()> {
    for corruption in ["delete-si", "truncate-si"] {
        let mock = TestDirectory::Mock(LuceneTestCase::new_mock_directory());
        // this test intentionally leaves a broken index behind
        set_check_index_on_close(&mock, false);
        let dir = mock.as_directory();
        write_two_segments(Arc::clone(&dir), None)?;

        // NOTE: relying on precise file naming, as testPriorBrokenCommitPoint above already does.
        if corruption == "delete-si" {
            dir.delete_file("_1.si")?;
        } else {
            truncate(&*dir, "_1.si")?;
        }

        // Reading the commit point names the segment whose .si could not be read, and keeps the
        // root cause: it is what names the file on disk.
        let e = read_last_commit_error(&dir)?;
        Assert::assert_true(is_instance(
            &e,
            "org.apache.lucene.index.CorruptSegmentInfoException",
        ));
        assert_equals_msg(Some(corruption), &Some("_1"), &e.corrupt_segment_name());
        // the root cause must be the codec's own failure, since that is what names the file on disk
        let cause = cause_of(&e);
        let text = java_throwable(cause).to_string();
        let message = format!("{corruption}: {text}");
        if corruption == "delete-si" {
            Assert::assert_true_msg(
                &message,
                is_instance(cause, "java.nio.file.NoSuchFileException")
                    || is_instance(cause, "java.io.FileNotFoundException"),
            );
        } else {
            Assert::assert_true_msg(&message, is_instance(cause, "java.io.IOException"));
        }
        Assert::assert_true_msg(&message, text.contains("_1.si"));

        // ... and CheckIndex reports it rather than only that something was unreadable
        let (status, out) = check_with_output(&dir)?;
        Assert::assert_false_msg(corruption, status.clean);
        Assert::assert_true_msg(corruption, status.missing_segments);
        assert_equals_msg(
            Some(corruption),
            &Some("_1"),
            &status.broken_segment_name.as_deref(),
        );
        Assert::assert_true_msg(&out, out.contains("could not read segment \"_1\""));
        drop(status);
        drop(dir);
        mock.close()?;
    }
    Ok(())
}

/// The anonymous `FilterIndexInput` of
/// `testSegmentInfoIOExceptionDoesNotThrowCorruptionException`: every read
/// fails.
struct FailingInput {
    inner: FilterIndexInput,
    name: String,
}

impl FailingInput {
    fn error<T>(&self) -> Result<T> {
        Err(simulated(&format!(
            "simulated I/O failure reading {}",
            self.name
        )))
    }
}

/// `new IOException(message)`.
fn simulated(message: &str) -> LuceneError {
    LuceneError::from(LuceneErrorKind::Io(std::io::Error::other(
        message.to_string(),
    )))
}

impl DataInput for FailingInput {
    fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
        self.inner.to_java_string()
    }
    fn read_byte(&mut self) -> Result<u8> {
        self.error()
    }
    fn read_bytes(&mut self, _b: Option<&mut [u8]>, _offset: usize, _len: usize) -> Result<()> {
        self.error()
    }
    fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
        self.inner.skip_bytes(num_bytes)
    }
}

impl IndexInput for FailingInput {
    fn close(&mut self) -> Result<()> {
        self.inner.close()
    }
    fn file_pointer(&self) -> Result<i64> {
        self.inner.file_pointer()
    }
    fn seek(&mut self, pos: i64) -> Result<()> {
        self.inner.seek(pos)
    }
    fn length(&self) -> i64 {
        self.inner.length()
    }
    fn slice(
        &self,
        slice_description: &str,
        offset: i64,
        length: i64,
    ) -> Result<Box<dyn IndexInput>> {
        self.inner.slice(slice_description, offset, length)
    }
    fn clone_input(&self) -> Result<Box<dyn IndexInput>> {
        self.inner.clone_input()
    }
    fn resource_description(&self) -> &str {
        self.inner.resource_description()
    }
}

/// Port of
/// `TestCheckIndex.testSegmentInfoIOExceptionDoesNotThrowCorruptionException`.
fn test_segment_info_io_exception_does_not_throw_corruption_exception() -> Result<()> {
    for failure in ["fail-open", "fail-read"] {
        let dir = LuceneTestCase::new_directory();
        write_two_segments(dir.as_directory(), None)?;

        let failing_dir: Arc<dyn Directory> = Arc::new(HookedDirectory::on_open_input(
            dir.as_directory(),
            move |super_, name, context| {
                if name != "_1.si" {
                    return None;
                }
                if failure == "fail-open" {
                    return Some(Err(simulated(&format!(
                        "simulated I/O failure opening {name}"
                    ))));
                }
                Some(super_.open_input(name, context).map(|input| {
                    let description = format!("failing({})", input.resource_description());
                    Box::new(FailingInput {
                        inner: FilterIndexInput::new(description, input),
                        name: name.to_string(),
                    }) as Box<dyn IndexInput>
                }))
            },
        ));

        let e = read_last_commit_error(&failing_dir)?;
        let throwable = java_throwable(&e);
        let label = format!("{failure}: {throwable}");
        Assert::assert_true_msg(&label, is_instance(&e, "java.io.IOException"));
        Assert::assert_false_msg(
            &label,
            is_instance(&e, "org.apache.lucene.index.CorruptIndexException"),
        );
        Assert::assert_true_msg(
            &label,
            throwable
                .message()
                .is_some_and(|m| m.starts_with("simulated I/O failure")),
        );

        // ... and CheckIndex does not blame the segment for it
        let mut checker = CheckIndex::new(Arc::clone(&failing_dir))?;
        let status = checker.check_index()?;
        Assert::assert_false_msg(failure, status.clean);
        Assert::assert_true_msg(failure, status.missing_segments);
        assert_equals_msg(Some(failure), &None, &status.broken_segment_name);
        checker.close()?;
        drop(status);
        drop(checker);
        drop(failing_dir);
        dir.close()?;
    }
    Ok(())
}

/// Every byte of `_1.si`, one flipped bit each: the commit names `_1` and keeps
/// the codec's error as the cause.
fn test_bit_flipped_segment_info() -> Result<()> {
    let mock = TestDirectory::Mock(LuceneTestCase::new_mock_directory());
    set_check_index_on_close(&mock, false);
    let dir = mock.as_directory();
    write_two_segments(Arc::clone(&dir), None)?;
    let length = dir.file_length("_1.si")? as usize;
    for at in 0..length {
        let bit = 1_u8 << random().next_int_bound(8);
        rewrite(&*dir, "_1.si", |bytes| bytes[at] ^= bit)?;
        let e = read_last_commit_error(&dir)?;
        let label = format!("byte {at} bit {bit}: {e}");
        assert_equals_msg(Some(&label), &Some("_1"), &e.corrupt_segment_name());
        let cause = java_throwable(cause_of(&e));
        Assert::assert_true_msg(&label, cause.is_instance("java.io.IOException"));
        rewrite(&*dir, "_1.si", |bytes| bytes[at] ^= bit)?;
    }
    // Restored byte by byte, the commit reads again.
    assert_equals(
        &2,
        &SegmentInfos::read_latest_commit(Arc::clone(&dir))?.size(),
    );
    drop(dir);
    mock.close()
}

/// The two forms of the `CheckIndex` message, for the latest commit and for an
/// older one (`CheckIndex.java`, 10.6.1).
fn test_broken_segment_messages() -> Result<()> {
    for (deleted, commit, which) in [
        ("_1.si", "segments_2", "latest"),
        ("_0.si", "segments_1", "old (not latest)"),
    ] {
        let mock = TestDirectory::Mock(LuceneTestCase::new_mock_directory());
        set_check_index_on_close(&mock, false);
        let dir = mock.as_directory();
        write_two_segments(
            Arc::clone(&dir),
            Some(Arc::new(DeleteNothingIndexDeletionPolicy)),
        )?;
        if deleted == "_0.si" {
            // Only the older commit may be broken: the latest one stops referring to segment 0.
            let iwc = IndexWriterConfig::new();
            iwc.set_merge_policy(Some(NoMergePolicy::instance()))?;
            iwc.set_index_deletion_policy(Some(Arc::new(DeleteNothingIndexDeletionPolicy)))?;
            let iw = IndexWriter::new(Arc::clone(&dir), iwc)?;
            iw.delete_documents_by_terms(vec![Term::from_text("id", "d0")])?;
            iw.commit()?;
            iw.close()?;
        }
        dir.delete_file(deleted)?;
        let segment = deleted.trim_end_matches(".si");
        let (status, out) = check_with_output(&dir)?;
        assert_equals(&Some(segment), &status.broken_segment_name.as_deref());
        // Commits are read newest first, so segments_2 is the first that still names segment 0.
        let commit = if deleted == "_0.si" {
            "segments_2"
        } else {
            commit
        };
        let expected = format!(
            "ERROR: could not read segment \"{segment}\" referenced by the {which} commit point in \
             segments file \"{commit}\": its {segment}.si is missing or corrupt"
        );
        Assert::assert_true_msg(&out, out.contains(&expected));
        drop(status);
        drop(dir);
        mock.close()?;
    }
    Ok(())
}

/// `AssertingBinaryDocValues.binaryValues` (10.6.1) accepts ascending
/// documents and rejects unsorted and duplicate ones.
fn test_asserting_bulk_binary_reads_need_ascending_docs() -> Result<()> {
    let dir = LuceneTestCase::new_directory();
    let writer = IndexWriter::new(dir.as_directory(), IndexWriterConfig::new())?;
    for i in 0..5u8 {
        let mut doc = Document::new();
        doc.add(BinaryDocValuesField::new("bin", BytesRef::new(vec![i])));
        writer.add_document(&doc)?;
    }
    writer.commit()?;
    writer.close()?;
    let reader = directory_reader::open(dir.as_directory())?;
    let read = |docs: &[i32]| -> Result<Vec<Option<BytesRef>>> {
        let leaf = Arc::clone(&reader).leaves()?[0].leaf_reader();
        let values = leaf.get_binary_doc_values("bin")?.expect("doc values");
        let mut values = AssertingBinaryDocValues::new(values, leaf.max_doc())?;
        let mut out = vec![None; docs.len()];
        values.binary_values_no_offsets(docs.len() as i32, docs, &mut out)?;
        Ok(out)
    };
    let ascending: Vec<_> = [1u8, 3, 4].map(|i| Some(BytesRef::new(vec![i]))).into();
    assert_eq!(read(&[1, 3, 4])?, ascending);
    for docs in [[1, 3, 2], [1, 3, 3]] {
        let error = read(&docs).expect_err("an assertion error");
        assert!(
            matches!(error.kind, LuceneErrorKind::AssertionError(_)),
            "{docs:?}: {error}"
        );
    }
    reader.close()?;
    dir.close()
}
