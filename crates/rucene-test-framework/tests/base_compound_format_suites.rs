//! The `BaseCompoundFormatTestCase` suites (rmp #352): the inherited cases
//! of `BaseIndexFileFormatTestCase` and `BaseCompoundFormatTestCase` run,
//! under the ported runner and `LuceneTestCase`'s rule chain, on the codec
//! Lucene's own subclass binds:
//!
//! * `org.apache.lucene.codecs.lucene90.TestLucene90CompoundFormat`
//!   (`lucene/core/src/test`): `private final Codec codec =
//!   TestUtil.getDefaultCodec()`.
//!
//! The own test methods of `TestLucene90CompoundFormat` are declared on its
//! binding.
//!
//! Each suite runs once on the seed `tests.seed` names (a random one when it
//! is unset); `RUCENE_SUITE_SEEDS=<n>` runs it on the first `n` seeds of
//! `suite_seeds::SEEDS` instead, reporting the pass counts.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use randomizedtesting::jdk::exception;
use randomizedtesting::jdk::random::Random;
use randomizedtesting::jdk::reflect::{modifier, Class, Constructor, Method};
use randomizedtesting::jdk::thread::Thread;
use randomizedtesting::jdk::util::shuffle;
use randomizedtesting::junit::Assert;
use rucene::codecs::codec_util;
use rucene::codecs::lucene90::compound;
use rucene::codecs::Codec;
use rucene::document::Document;
use rucene::error::{LuceneError, LuceneErrorKind, Result};
use rucene::index::index_file_names::{segment_file_name, COMPOUND_FILE_ENTRIES_EXTENSION};
use rucene::index::SegmentInfo;
use rucene::store::java_nio_file::no_such_file_exception;
use rucene::store::mmap::MMapDirectory;
use rucene::store::{
    DataAccessHint, DataInput, Directory, IOContext, IndexInput, NativeFSLockFactory,
    DEFAULT_IO_CONTEXT,
};
use rucene::util::IOUtils;
use rucene_test_framework::index::base_compound_format_test_case::{
    self, BaseCompoundFormatTestCase,
};
use rucene_test_framework::index::base_index_file_format_test_case::{
    format_test, tear_down, BaseIndexFileFormatTestCase, FormatTestInstance,
};
use rucene_test_framework::util::java_exceptions::expect_throws;
use rucene_test_framework::util::{LuceneTestCase, TestUtil};

mod hook_directory;
mod suite_draws;
mod suite_seeds;
use hook_directory::{own, render, DirectoryHooks, HookDirectory, HookInput, InputHooks};
use suite_seeds::run_suite;

/// A compound suite whose `codec` field holds the codec `getCodec()` returns,
/// overriding `shouldTestMergeInstance()` when `merge_instance` is set.
struct CompoundSuite {
    codec: Arc<dyn Codec>,
    merge_instance: bool,
}

impl BaseIndexFileFormatTestCase for CompoundSuite {
    fn get_codec(&self) -> Arc<dyn Codec> {
        Arc::clone(&self.codec)
    }

    fn should_test_merge_instance(&self) -> bool {
        self.merge_instance
    }

    fn add_random_fields(&self, doc: &mut Document) {
        self.compound_add_random_fields(doc);
    }

    fn as_compound(&self) -> Option<&dyn BaseCompoundFormatTestCase> {
        Some(self)
    }
}

impl BaseCompoundFormatTestCase for CompoundSuite {}

/// `TestLucene90CompoundFormat`: `private final Codec codec =
/// TestUtil.getDefaultCodec()`.
fn lucene90_class() -> Arc<Class> {
    Class::builder("org.apache.lucene.codecs.lucene90.TestLucene90CompoundFormat")
        .extends(&base_compound_format_test_case::class())
        .constructor(Constructor::no_args(|| {
            FormatTestInstance::new(Arc::new(CompoundSuite {
                codec: TestUtil::get_default_codec(),
                merge_instance: false,
            }))
        }))
        .method(format_test("testFileLengthOrdering", |_| {
            test_file_length_ordering()
        }))
        .method(format_test(
            "testRandomAndSequentialReadsUseTheirOwnMapping",
            |_| test_random_and_sequential_reads_use_their_own_mapping(),
        ))
        .method(format_test("testNoSecondMappingWhenNotNeeded", |_| {
            test_no_second_mapping_when_not_needed()
        }))
        .method(format_test(
            "testFallBackToTheReaderMappingWhenTheFileIsGone",
            |_| test_fall_back_to_the_reader_mapping_when_the_file_is_gone(),
        ))
        .method(format_test("testEachAdviceReadsItsOwnMapping", |_| {
            test_each_advice_reads_its_own_mapping()
        }))
        .method(format_test("testNoOpenOnceClosed", |_| {
            test_no_open_once_closed()
        }))
        .method(format_test("testAFailedOpenKeepsNothingOpen", |_| {
            test_a_failed_open_keeps_nothing_open()
        }))
        .method(format_test("testConcurrentOpensMapOnce", |_| {
            test_concurrent_opens_map_once()
        }))
        .method(format_test("testClosingAnInputKeepsTheOthers", |_| {
            test_closing_an_input_keeps_the_others()
        }))
        .build()
}

/// Port of `TestLucene90CompoundFormat.testFileLengthOrdering`.
fn test_file_length_ordering() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let dir = directory.as_directory();
    // Setup the test segment
    let segment = "_123";
    let chunk = 1024; // internal buffer size used by the stream
    let si = base_compound_format_test_case::new_segment_info(&dir, segment)?;
    let seg_id = si.id();
    let mut ordered_files: Vec<String> = Vec::new();
    let mut random_file_size = LuceneTestCase::random().next_int_range(0, chunk);
    for i in 0..10 {
        let filename = format!("{segment}.{i}");
        base_compound_format_test_case::create_random_file(
            &*dir,
            &filename,
            random_file_size,
            &seg_id,
        )?;
        // increase the next files size by a random amount
        random_file_size += LuceneTestCase::random().next_int_range(1, 100);
        ordered_files.push(filename);
    }
    let mut shuffled_files = ordered_files.clone();
    shuffle(&mut shuffled_files, &*LuceneTestCase::random());
    si.set_files(shuffled_files)?;
    si.codec()
        .unwrap_or_else(|| exception::throw_without_message("java.lang.NullPointerException"))
        .compound_format()
        .write(&*dir, &si, &*DEFAULT_IO_CONTEXT)?;

    // entries file should contain files ordered by their size
    let entries_file_name = segment_file_name(&si.name, "", COMPOUND_FILE_ENTRIES_EXTENSION);
    {
        let mut entries_stream = dir.open_checksum_input(&entries_file_name)?;
        let result = IOUtils::try_block(|| -> Result<()> {
            codec_util::check_index_header(
                &mut *entries_stream,
                compound::ENTRY_CODEC,
                compound::VERSION_START,
                compound::VERSION_CURRENT,
                &si.id(),
                "",
            )?;
            let num_entries = entries_stream.read_v_int()?;
            let mut last_offset = 0i64;
            let mut last_length = 0i64;
            #[allow(clippy::needless_range_loop)] // Java's indexed loop, kept as the test writes it
            for i in 0..num_entries as usize {
                let id = entries_stream.read_string()?;
                Assert::assert_equals_str(
                    None,
                    Some(&ordered_files[i]),
                    Some(&format!("{segment}{id}")),
                );
                let offset = entries_stream.read_long()?;
                Assert::assert_true(offset > last_offset);
                last_offset = offset;
                let length = entries_stream.read_long()?;
                Assert::assert_true(length >= last_length);
                last_length = length;
            }
            Ok(())
        });
        // `catch (Throwable) { priorE = exception; } finally { checkFooter(entriesStream, priorE); }`
        codec_util::check_footer_after(&mut *entries_stream, result)?;
        entries_stream.close()?;
    }
    drop(dir);
    directory.close()
}

/// `RANDOM`.
fn random_context() -> Box<dyn IOContext> {
    DEFAULT_IO_CONTEXT.with_hints(&[Arc::new(DataAccessHint::Random)])
}

/// `SEQUENTIAL`.
fn sequential_context() -> Box<dyn IOContext> {
    DEFAULT_IO_CONTEXT.with_hints(&[Arc::new(DataAccessHint::Sequential)])
}

/// `IOContext.DEFAULT`.
fn normal_context() -> Box<dyn IOContext> {
    own(&*DEFAULT_IO_CONTEXT)
}

/// `writeCompound(dir, length)`.
fn write_compound_of(dir: &Arc<dyn Directory>, length: i32) -> Result<SegmentInfo> {
    let si = base_compound_format_test_case::new_segment_info(dir, "_123")?;
    let mut files = Vec::new();
    for i in 0..2 {
        let name = format!("_123.{i}");
        base_compound_format_test_case::create_random_file(&**dir, &name, length, &si.id())?;
        files.push(name);
    }
    si.set_files(files)?;
    TestUtil::get_default_codec()
        .compound_format()
        .write(&**dir, &si, &*DEFAULT_IO_CONTEXT)?;
    Ok(si)
}

/// `writeCompound(dir)`.
fn write_compound(dir: &Arc<dyn Directory>) -> Result<SegmentInfo> {
    write_compound_of(dir, LuceneTestCase::random().next_int_range(1, 4096))
}

/// `si.getCodec().compoundFormat().getCompoundReader(dir, si)`.
fn compound_reader(dir: &Arc<dyn Directory>, si: &SegmentInfo) -> Result<Arc<dyn Directory>> {
    let reader = TestUtil::get_default_codec()
        .compound_format()
        .get_compound_reader(dir, si)?;
    Ok(Arc::from(reader as Box<dyn Directory>))
}

/// `DataOpens`: records the contexts the compound data file is opened with
/// and counts closes. Its slices are efficient for a context like
/// memory-mapped inputs using `MMapDirectory.ADVISE_BY_CONTEXT`, or for every
/// context.
struct DataOpens {
    state: Arc<DataOpensState>,
}

#[derive(Default)]
struct DataOpensState {
    opens: Mutex<Vec<String>>,
    serves_every_context: bool,
    closes: AtomicUsize,
    advised: Mutex<BTreeSet<String>>,
    gone: AtomicBool,
    fail_next_open: AtomicBool,
    fail_next_slice: AtomicBool,
}

impl DataOpensState {
    fn new(advises: bool) -> Arc<Self> {
        Arc::new(Self {
            serves_every_context: !advises,
            ..Self::default()
        })
    }
    /// `new DataOpens(base)`.
    fn over(self: &Arc<Self>, base: &Arc<dyn Directory>) -> Arc<dyn Directory> {
        Arc::new(HookDirectory::new(
            Arc::clone(base),
            Arc::new(DataOpens {
                state: Arc::clone(self),
            }),
        ))
    }
    fn opens(&self) -> Vec<String> {
        self.opens.lock().unwrap().clone()
    }
    fn closes(&self) -> usize {
        self.closes.load(Ordering::SeqCst)
    }
}

impl DirectoryHooks for DataOpens {
    fn open_input(
        &self,
        r#in: &dyn Directory,
        name: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexInput>> {
        if !name.ends_with(".cfs") {
            return r#in.open_input(name, context);
        }
        let state = &self.state;
        if state.gone.load(Ordering::SeqCst) && !state.opens().is_empty() {
            return Err(LuceneError::from(LuceneErrorKind::Io(
                no_such_file_exception(name),
            )));
        }
        if state.fail_next_open.swap(false, Ordering::SeqCst) {
            return Err(LuceneError::from(LuceneErrorKind::Io(
                std::io::Error::other(format!("simulated failure opening {name}")),
            )));
        }
        state.opens.lock().unwrap().push(render(context));
        Ok(Box::new(HookInput::new(
            name.to_string(),
            r#in.open_input(name, context)?,
            Arc::new(DataInputHooks {
                state: Arc::clone(state),
            }),
        )))
    }
}

/// The anonymous `FilterIndexInput` of `DataOpens.openInput`.
struct DataInputHooks {
    state: Arc<DataOpensState>,
}

impl InputHooks for DataInputHooks {
    fn on_close(&self) {
        self.state.closes.fetch_add(1, Ordering::SeqCst);
    }
    fn wrap_clone(self: Arc<Self>, input: Box<dyn IndexInput>) -> Box<dyn IndexInput> {
        input
    }
    fn wrap_slice(self: Arc<Self>, input: Box<dyn IndexInput>) -> Box<dyn IndexInput> {
        input
    }
    fn wrap_slice_with_context(
        self: Arc<Self>,
        slice: &mut dyn FnMut() -> Result<Box<dyn IndexInput>>,
        context: &dyn IOContext,
    ) -> Option<Result<Box<dyn IndexInput>>> {
        self.state.advised.lock().unwrap().insert(render(context));
        if self.state.fail_next_slice.swap(false, Ordering::SeqCst) {
            return Some(Err(LuceneError::from(LuceneErrorKind::Io(
                std::io::Error::other("simulated failure slicing"),
            ))));
        }
        Some(slice().map(|input| {
            Arc::new(Advised {
                context: own(context),
                advises: !self.state.serves_every_context,
            })
            .over(input)
        }))
    }
}

/// `Advised`.
struct Advised {
    context: Box<dyn IOContext>,
    advises: bool,
}

impl Advised {
    fn over(self: Arc<Self>, input: Box<dyn IndexInput>) -> Box<dyn IndexInput> {
        Box::new(HookInput::new(
            format!("Advised({})", input.resource_description()),
            input,
            self,
        ))
    }
}

impl InputHooks for Advised {
    fn is_efficient_for(&self, other: &dyn IOContext) -> bool {
        !self.advises || hook_directory::advice_serves("", &*self.context, other)
    }
    fn wrap_clone(self: Arc<Self>, input: Box<dyn IndexInput>) -> Box<dyn IndexInput> {
        self.over(input)
    }
    fn wrap_slice(self: Arc<Self>, input: Box<dyn IndexInput>) -> Box<dyn IndexInput> {
        self.over(input)
    }
}

/// `try (IndexInput expected = base.openInput(file, IOContext.DEFAULT)) {
/// assertSameStreams(file, expected, input); }`.
fn assert_same_as_base(
    base: &Arc<dyn Directory>,
    file: &str,
    input: &mut dyn IndexInput,
) -> Result<()> {
    let mut expected = base.open_input(file, &*DEFAULT_IO_CONTEXT)?;
    base_compound_format_test_case::assert_same_streams(file, &mut *expected, input)?;
    expected.close()
}

/// `TestLucene90CompoundFormat.testRandomAndSequentialReadsUseTheirOwnMapping`:
/// random and sequential reads of an inner file use mappings of their own, in
/// either order.
fn test_random_and_sequential_reads_use_their_own_mapping() -> Result<()> {
    let orders: [[Box<dyn IOContext>; 3]; 3] = [
        [random_context(), normal_context(), sequential_context()],
        [sequential_context(), normal_context(), random_context()],
        [normal_context(), random_context(), sequential_context()],
    ];
    let normal = render(&*DEFAULT_IO_CONTEXT);
    for order in &orders {
        let directory = LuceneTestCase::new_directory();
        let base = directory.as_directory();
        let si = write_compound(&base)?;
        let state = DataOpensState::new(true);
        let dir = state.over(&base);
        let mappings = if render(&*order[0]) == normal { 1 } else { 2 };
        let order_names: Vec<String> = order.iter().map(|c| render(&**c)).collect();
        {
            let cfs = compound_reader(&dir, &si)?;
            for file in ["_123.0", "_123.1"] {
                let mut inputs = Vec::new();
                for _ in 0..2 {
                    for context in order {
                        inputs.push(cfs.open_input(file, &**context)?);
                    }
                }
                for input in &mut inputs {
                    assert_same_as_base(&base, file, &mut **input)?;
                }
                for mut input in inputs {
                    input.close()?;
                }
            }
            Assert::assert_equals_msg(
                Some(&order_names.join(", ")),
                format!("{:?}", vec![normal.clone(); mappings]),
                format!("{:?}", state.opens()),
            );
            let expected: BTreeSet<String> = if mappings == 1 {
                BTreeSet::from([normal.clone()])
            } else {
                BTreeSet::from([render(&*random_context()), render(&*sequential_context())])
            };
            Assert::assert_equals_msg(
                Some("each copy keeps the advice of its first slice"),
                format!("{expected:?}"),
                format!("{:?}", state.advised.lock().unwrap()),
            );
            Assert::assert_equals(0usize, state.closes());
            cfs.close()?;
        }
        Assert::assert_equals_msg(Some("closed with the reader"), mappings, state.closes());
        drop((dir, si, base));
        directory.close()?;
    }
    Ok(())
}

/// `TestLucene90CompoundFormat.testNoSecondMappingWhenNotNeeded`: no second
/// mapping when inputs serve every context.
fn test_no_second_mapping_when_not_needed() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let base = directory.as_directory();
    let si = write_compound(&base)?;
    let state = DataOpensState::new(false);
    let cfs = compound_reader(&state.over(&base), &si)?;
    let mut search = cfs.open_input("_123.0", &*random_context())?;
    let mut sequential = cfs.open_input("_123.0", &*sequential_context())?;
    Assert::assert_equals(1usize, state.opens().len());
    assert_same_as_base(&base, "_123.0", &mut *sequential)?;
    assert_same_as_base(&base, "_123.0", &mut *search)?;
    sequential.close()?;
    search.close()?;
    cfs.close()?;
    Assert::assert_equals(1usize, state.closes());
    drop((cfs, si, base));
    directory.close()
}

/// `TestLucene90CompoundFormat.testFallBackToTheReaderMappingWhenTheFileIsGone`.
fn test_fall_back_to_the_reader_mapping_when_the_file_is_gone() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let base = directory.as_directory();
    let si = write_compound(&base)?;
    let state = DataOpensState::new(true);
    let cfs = compound_reader(&state.over(&base), &si)?;
    let file = "_123.0";
    let mut search = cfs.open_input(file, &*random_context())?;
    state.gone.store(true, Ordering::SeqCst);
    let mut sequential = cfs.open_input(file, &*sequential_context())?;
    assert_same_as_base(&base, file, &mut *sequential)?;
    sequential.close()?;
    assert_same_as_base(&base, file, &mut *search)?;
    search.close()?;
    Assert::assert_equals(1usize, state.opens().len());
    cfs.close()?;
    Assert::assert_equals(1usize, state.closes());
    drop((cfs, si, base));
    directory.close()
}

/// `address(in)`.
fn address(r#in: &dyn IndexInput) -> Result<usize> {
    let access = r#in
        .as_memory_segment_access_input()
        .expect("a mapped input is a MemorySegmentAccessInput");
    Ok(access
        .segment_slice_or_null(0, 1)?
        .expect("one byte is in one segment")
        .address())
}

/// `TestLucene90CompoundFormat.testEachAdviceReadsItsOwnMapping`: on
/// `MMapDirectory`, random and sequential reads of an inner file use
/// different mappings.
fn test_each_advice_reads_its_own_mapping() -> Result<()> {
    let mut mmap = MMapDirectory::open(LuceneTestCase::create_temp_dir_prefix("cfsAdvice"))?;
    mmap.set_read_advice(MMapDirectory::advise_by_context());
    let dir: Arc<dyn Directory> = Arc::new(mmap);
    // larger than a page, so that inner files get advised
    let si = write_compound_of(&dir, 1 << 17)?;
    let cfs = compound_reader(&dir, &si)?;
    let mut search = cfs.open_input("_123.0", &*random_context())?;
    let mut other_search = cfs.open_input("_123.0", &*random_context())?;
    let mut sequential = cfs.open_input("_123.0", &*sequential_context())?;
    Assert::assert_equals(address(&*search)?, address(&*other_search)?);
    Assert::assert_equals(
        MMapDirectory::supports_madvise(),
        address(&*search)? != address(&*sequential)?,
    );
    assert_same_as_base(&dir, "_123.0", &mut *sequential)?;
    for input in [&mut sequential, &mut other_search, &mut search] {
        input.close()?;
    }
    cfs.close()?;
    dir.close()
}

/// `TestLucene90CompoundFormat.testNoOpenOnceClosed`, and a second `close()`
/// that closes nothing again.
fn test_no_open_once_closed() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let base = directory.as_directory();
    let si = write_compound(&base)?;
    let state = DataOpensState::new(true);
    let cfs = compound_reader(&state.over(&base), &si)?;
    cfs.close()?;
    expect_throws("org.apache.lucene.store.AlreadyClosedException", || {
        cfs.open_input("_123.0", &*sequential_context())
    });
    Assert::assert_equals(1usize, state.opens().len());
    Assert::assert_equals(1usize, state.closes());
    cfs.close()?;
    Assert::assert_equals(1usize, state.closes());
    drop((cfs, si, base));
    directory.close()
}

/// `TestLucene90CompoundFormat.testAFailedOpenKeepsNothingOpen`.
fn test_a_failed_open_keeps_nothing_open() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let base = directory.as_directory();
    let si = write_compound(&base)?;
    let state = DataOpensState::new(true);
    let cfs = compound_reader(&state.over(&base), &si)?;
    let mut search = cfs.open_input("_123.0", &*random_context())?;
    state.fail_next_open.store(true, Ordering::SeqCst);
    expect_throws("java.io.IOException", || {
        cfs.open_input("_123.0", &*sequential_context())
    });
    Assert::assert_equals(1usize, state.opens().len());
    let mut sequential = cfs.open_input("_123.0", &*sequential_context())?;
    assert_same_as_base(&base, "_123.0", &mut *sequential)?;
    sequential.close()?;
    Assert::assert_equals_msg(
        Some("the next open maps the file"),
        2usize,
        state.opens().len(),
    );
    assert_same_as_base(&base, "_123.0", &mut *search)?;
    search.close()?;
    cfs.close()?;
    Assert::assert_equals(2usize, state.closes());
    drop((cfs, si, base));
    directory.close()
}

/// `TestLucene90CompoundFormat.testConcurrentOpensMapOnce`.
fn test_concurrent_opens_map_once() -> Result<()> {
    let directory = LuceneTestCase::new_directory();
    let base = directory.as_directory();
    let si = write_compound(&base)?;
    let state = DataOpensState::new(true);
    let cfs = compound_reader(&state.over(&base), &si)?;
    let mut first = cfs.open_input("_123.0", &*random_context())?;
    let mut second = cfs.open_input("_123.1", &*random_context())?;
    let thread_count = 2 + LuceneTestCase::random().next_int_bound(4) as usize;
    let start = Arc::new(std::sync::Barrier::new(thread_count + 1));
    let failures: Arc<Mutex<Vec<String>>> = Arc::default();
    let threads: Vec<Thread> = (0..thread_count)
        .map(|t| {
            let (cfs, start, failures) =
                (Arc::clone(&cfs), Arc::clone(&start), Arc::clone(&failures));
            let thread = Thread::unnamed(move || {
                start.wait();
                let result = (|| -> Result<()> {
                    let mut r#in =
                        cfs.open_input(&format!("_123.{}", t % 2), &*sequential_context())?;
                    let length = r#in.length();
                    r#in.seek(length)?;
                    r#in.close()
                })();
                if let Err(e) = result {
                    failures.lock().unwrap().push(e.to_string());
                }
            });
            thread.start();
            thread
        })
        .collect();
    start.wait();
    for thread in &threads {
        if let Err(payload) = thread.join() {
            std::panic::resume_unwind(payload);
        }
    }
    Assert::assert_equals("[]".to_string(), format!("{:?}", failures.lock().unwrap()));
    Assert::assert_equals(2usize, state.opens().len());
    for search in [&mut first, &mut second] {
        let length = search.length();
        search.seek(length)?;
        search.close()?;
    }
    cfs.close()?;
    Assert::assert_equals(2usize, state.closes());
    drop((threads, cfs, si, base));
    directory.close()
}

/// `TestLucene90CompoundFormat.testClosingAnInputKeepsTheOthers`: closing an
/// input of an inner file does not close the other inputs of that file.
fn test_closing_an_input_keeps_the_others() -> Result<()> {
    let dir: Arc<dyn Directory> = Arc::new(MMapDirectory::with_options(
        LuceneTestCase::create_temp_dir(),
        Box::new(NativeFSLockFactory),
        1 << 10,
    )?);
    let si = base_compound_format_test_case::new_segment_info(&dir, "_123")?;
    base_compound_format_test_case::create_sequence_file(
        &*dir,
        "_123.d1",
        0,
        10_000,
        &si.id(),
        "suffix",
    )?;
    si.set_files(vec!["_123.d1".to_string()])?;
    TestUtil::get_default_codec()
        .compound_format()
        .write(&*dir, &si, &*DEFAULT_IO_CONTEXT)?;
    let cfs = compound_reader(&dir, &si)?;
    let context = random_context();
    cfs.open_input("_123.d1", &*context)?.close()?;
    let mut actual = cfs.open_input("_123.d1", &*context)?;
    assert_same_as_base(&dir, "_123.d1", &mut *actual)?;
    actual.close()?;
    cfs.close()?;
    dir.close()
}

/// `MMapDirectory`'s default advises no input, so one mapping of the `.cfs`
/// serves every context (`MMapDirectory.java`, `readAdvice`).
#[test]
fn the_default_advice_maps_the_compound_file_once() {
    let temp = std::env::temp_dir().join(format!("rucene-cfs-advice-{}", std::process::id()));
    std::fs::create_dir_all(&temp).unwrap();
    let dir: Arc<dyn Directory> = Arc::new(MMapDirectory::open(temp.clone()).unwrap());
    let si = one_file_compound(&dir);
    let state = DataOpensState::new(true);
    // Records the opens; the slices are those of the mapped input.
    struct Pass(Arc<DataOpensState>);
    impl DirectoryHooks for Pass {
        fn open_input(
            &self,
            r#in: &dyn Directory,
            name: &str,
            context: &dyn IOContext,
        ) -> Result<Box<dyn IndexInput>> {
            if name.ends_with(".cfs") {
                self.0.opens.lock().unwrap().push(render(context));
            }
            r#in.open_input(name, context)
        }
    }
    let recorded: Arc<dyn Directory> = Arc::new(HookDirectory::new(
        Arc::clone(&dir),
        Arc::new(Pass(Arc::clone(&state))),
    ));
    let cfs = compound_reader(&recorded, &si).unwrap();
    let mut inputs: Vec<_> = [
        random_context(),
        sequential_context(),
        normal_context(),
        random_context(),
    ]
    .iter()
    .map(|c| cfs.open_input("_1.dat", &**c).unwrap())
    .collect();
    assert_eq!(state.opens(), [render(&*DEFAULT_IO_CONTEXT)]);
    let first = address(&*inputs[0]).unwrap();
    for input in &mut inputs {
        assert_eq!(address(&**input).unwrap(), first);
        input.close().unwrap();
    }
    cfs.close().unwrap();
    std::fs::remove_dir_all(&temp).unwrap();
}

/// A compound segment `_1` with the one file `_1.dat`, larger than a page.
fn one_file_compound(dir: &Arc<dyn Directory>) -> SegmentInfo {
    let id = rucene::util::StringHelper::random_id();
    let si = SegmentInfo::new(
        Arc::clone(dir),
        rucene::util::Version::LATEST,
        None,
        "_1".to_string(),
        1,
        false,
        false,
        TestUtil::get_default_codec(),
        Default::default(),
        id,
        Default::default(),
        None,
    )
    .unwrap();
    let mut out = dir.create_output("_1.dat", &*DEFAULT_IO_CONTEXT).unwrap();
    codec_util::write_index_header(&mut *out, "Foo", 0, &id, "").unwrap();
    let bytes = vec![7u8; 1 << 17];
    out.write_bytes(&bytes, 0, bytes.len()).unwrap();
    codec_util::write_footer(&mut *out).unwrap();
    out.close().unwrap();
    si.set_files(vec!["_1.dat".to_string()]).unwrap();
    TestUtil::get_default_codec()
        .compound_format()
        .write(&**dir, &si, &*DEFAULT_IO_CONTEXT)
        .unwrap();
    si
}

/// A copy whose first slice fails stays open and registered until the reader
/// closes (`Lucene90CompoundReader.openInput` adds it to `copies` before it
/// slices it), and the next open reads through it.
#[test]
fn a_copy_whose_slice_fails_stays_open_until_close() {
    let base: Arc<dyn Directory> = Arc::new(rucene::store::ByteBuffersDirectory::new());
    let si = one_file_compound(&base);
    // The first copy is sliced before the second is opened, so the open of the
    // second arms the failure.
    struct FailTheSliceOfTheSecondOpen(DataOpens, AtomicUsize);
    impl DirectoryHooks for FailTheSliceOfTheSecondOpen {
        fn open_input(
            &self,
            r#in: &dyn Directory,
            name: &str,
            context: &dyn IOContext,
        ) -> Result<Box<dyn IndexInput>> {
            let input = self.0.open_input(r#in, name, context)?;
            if name.ends_with(".cfs") && self.1.fetch_add(1, Ordering::SeqCst) == 1 {
                self.0.state.fail_next_slice.store(true, Ordering::SeqCst);
            }
            Ok(input)
        }
    }
    let state = DataOpensState::new(true);
    let dir: Arc<dyn Directory> = Arc::new(HookDirectory::new(
        Arc::clone(&base),
        Arc::new(FailTheSliceOfTheSecondOpen(
            DataOpens {
                state: Arc::clone(&state),
            },
            AtomicUsize::new(0),
        )),
    ));
    let cfs = compound_reader(&dir, &si).unwrap();
    let mut search = cfs.open_input("_1.dat", &*random_context()).unwrap();
    let error = cfs
        .open_input("_1.dat", &*sequential_context())
        .map(|_| ())
        .unwrap_err();
    assert!(
        error.to_string().contains("simulated failure slicing"),
        "{error}"
    );
    assert_eq!((state.opens().len(), state.closes()), (2, 0));
    let mut sequential = cfs.open_input("_1.dat", &*sequential_context()).unwrap();
    assert_eq!(state.opens().len(), 2, "the registered copy serves it");
    sequential.close().unwrap();
    search.close().unwrap();
    assert_eq!(state.closes(), 0);
    cfs.close().unwrap();
    assert_eq!(state.closes(), 2);
}

/// Opens race with `close()`: an open that comes first reads its file, one
/// that comes later raises `AlreadyClosedException`, and every copy is closed.
#[test]
fn opens_racing_with_close_leave_no_copy_open() {
    for _ in 0..200 {
        let base: Arc<dyn Directory> = Arc::new(rucene::store::ByteBuffersDirectory::new());
        let si = one_file_compound(&base);
        let state = DataOpensState::new(true);
        let cfs = compound_reader(&state.over(&base), &si).unwrap();
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for context in [random_context(), sequential_context(), normal_context()] {
                let (cfs, start) = (&cfs, &start);
                scope.spawn(move || {
                    start.wait();
                    match cfs.open_input("_1.dat", &*context) {
                        Ok(_) => {}
                        Err(e) => assert!(
                            matches!(e.kind, LuceneErrorKind::AlreadyClosed { .. }),
                            "{e}"
                        ),
                    }
                });
            }
            start.wait();
            cfs.close().unwrap();
        });
        assert_eq!(state.opens().len(), state.closes());
    }
}

// -----------------------------------------------------------------------------
// The seeded-draw oracle: TestCompoundSuiteDraws
// -----------------------------------------------------------------------------

/// The rows `TestCompoundSuiteDraws` records: `<method>\tnext\t<long>`.
static DRAWS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// `TestCompoundSuiteDraws` of `BaseFormatSuitesOracle`: the codec of
/// `TestLucene90CompoundFormat`, recording the next `random().nextLong()` after
/// each test and after the class.
fn draws_class() -> Arc<Class> {
    Class::builder("org.apache.lucene.tests.index.TestCompoundSuiteDraws")
        .extends(&base_compound_format_test_case::class())
        .constructor(Constructor::no_args(|| {
            FormatTestInstance::new(Arc::new(CompoundSuite {
                codec: TestUtil::get_default_codec(),
                merge_instance: false,
            }))
        }))
        .method(
            Method::new("tearDown")
                .throws(&["java.lang.Exception"])
                .body(|inst: &mut FormatTestInstance| {
                    DRAWS.lock().unwrap().push(format!(
                        "{}\tnext\t{}",
                        LuceneTestCase::get_test_name().unwrap_or_default(),
                        LuceneTestCase::random().next_long()
                    ));
                    tear_down(inst);
                }),
        )
        .method(
            Method::new("recordClassDraw")
                .modifiers(modifier::PUBLIC | modifier::STATIC)
                .annotate(randomizedtesting::junit::AfterClass)
                .static_body(|| {
                    DRAWS.lock().unwrap().push(format!(
                        "#class\tnext\t{}",
                        LuceneTestCase::random().next_long()
                    ));
                }),
        )
        .build()
}

/// One suite of this binary at a time: the runner's state is process-wide.
static SUITES: Mutex<()> = Mutex::new(());

/// Seeded-draw parity with Lucene (rmp #352): every row of
/// `base_compound_draws.tsv` (`BaseFormatSuitesOracle`) must be equal.
#[test]
fn test_compound_suite_draws_match_lucene() {
    let _one = SUITES.lock().unwrap_or_else(|e| e.into_inner());
    suite_draws::assert_draws_match("base_compound_draws.tsv", draws_class, &DRAWS);
}

#[test]
fn test_lucene90_compound_format() {
    let _one = SUITES.lock().unwrap_or_else(|e| e.into_inner());
    run_suite(lucene90_class);
}
