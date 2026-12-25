//! Parity of the merge policies with **Lucene 10.6.1**: the merges chosen,
//! the return kind (`null` or a specification, empty or not) and every `MP`
//! message, over random segment lists.
//!
//! The Lucene side is [`MergePolicyParity.java`](SOURCE), run on the local JDK
//! with the Lucene 10.6.1 jars of the local Maven repository. Both sides draw
//! each case from the same hash of its number: a policy (`LogDocMergePolicy`,
//! `LogByteSizeMergePolicy` or `TieredMergePolicy`, with random settings, bare
//! or behind `FilterMergePolicy`, `OneMergeWrappingMergePolicy`,
//! `SoftDeletesRetentionMergePolicy` or `ForceMergePolicy`; or
//! `NoMergePolicy`) and up to 39 segments of random sizes, with deletions not
//! yet committed, some of them already merging. Each case asks for natural,
//! full-flush, forced and forced-deletes merges and for the compound choice of
//! every segment.
//!
//! Two parts of a message are unreproducible in Java itself and are
//! normalised on both sides: the order of the entries of `segmentsToMerge`,
//! keyed by identity, and the identity hash of `SegmentSizeAndDocs`.
//!
//! The JVM runs without HotSpot's LIBM intrinsics, whose `Math.pow` and
//! `Math.log` `rucene::util::java_math` does not reproduce (its declared
//! divergence).

#[path = "../../../tests/jvm_fixture/mod.rs"]
mod jvm_fixture;

use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::sync::{Arc, Mutex};

use rucene::codecs::Lucene104Codec;
use rucene::document::{Document, NumericDocValuesField};
use rucene::error::Result;
use rucene::index::codec_reader::CodecReader;
use rucene::index::directory_reader;
use rucene::index::filter_reader::FilterCodecReader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::{
    FilterMergePolicy, LogMergePolicy, MergeContext, MergePolicy, MergeSpecification, MergeTrigger,
    NoMergePolicy, OneMerge, OneMergeWrappingMergePolicy, SoftDeletesRetentionMergePolicy,
    TieredMergePolicy,
};
use rucene::index::segment_info::{SegmentCommitInfo, SegmentInfo};
use rucene::index::segment_infos::SegmentInfos;
use rucene::search::MatchAllDocsQuery;
use rucene::store::{ByteBuffersDirectory, Directory, IOContext, IndexInput, IndexOutput, Lock};
use rucene::util::{FixedBitSet, InfoStream, Version};
use rucene_test_framework::index::force_merge_policy::ForceMergePolicy;

/// The Java program.
const SOURCE: &str = include_str!("merge_policy_parity/MergePolicyParity.java");

/// The number of random cases.
const CASES: i64 = 10_000;

/// `MergePolicyParity.bits` and its helpers.
struct Random {
    seed: i64,
    calls: i64,
}

impl Random {
    fn rnd(&mut self, bound: i32) -> i32 {
        let mut z = self
            .seed
            .wrapping_mul(1_000_003)
            .wrapping_add(self.calls)
            .wrapping_add(0x9E37_79B9_7F4A_7C15_u64 as i64) as u64;
        self.calls += 1;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % bound as u64) as i32
    }

    fn pick(&mut self, values: &[f64]) -> f64 {
        values[self.rnd(values.len() as i32) as usize]
    }

    /// `MergePolicyParity.policy`.
    fn policy(&mut self) -> Result<Arc<dyn MergePolicy>> {
        let kind = self.rnd(3);
        let policy: Arc<dyn MergePolicy> = if kind == 2 {
            let mut p = TieredMergePolicy::new();
            p.set_max_merge_at_once(2 + self.rnd(12))?;
            p.set_segments_per_tier(2.0 + f64::from(self.rnd(20)) / 2.0)?;
            p.set_floor_segment_mb(self.pick(&[0.01, 1.0, 16.0]))?;
            p.set_max_merged_segment_mb(self.pick(&[5.0, 100.0, 5120.0]))?;
            p.set_deletes_pct_allowed(f64::from(1 + self.rnd(50)))?;
            p.set_force_merge_deletes_pct_allowed(self.pick(&[0.0, 10.0, 50.0]))?;
            p.set_target_search_concurrency(1 + self.rnd(4))?;
            Arc::new(p)
        } else {
            let mut p = if kind == 0 {
                let mut p = LogMergePolicy::by_doc_count();
                p.set_min_merge_docs(self.pick(&[0.0, 10.0, 1000.0]) as i32);
                p
            } else {
                let mut p = LogMergePolicy::by_byte_size();
                p.set_min_merge_mb(self.pick(&[0.0, 1.0, 16.0]));
                p.set_max_merge_mb(self.pick(&[20.0, 200.0, 2048.0]));
                if self.rnd(2) == 0 {
                    p.set_max_merge_mb_for_forced_merge(self.pick(&[2.0, 20.0, 200.0]));
                }
                p
            };
            p.set_merge_factor(2 + self.rnd(10))?;
            p.set_calibrate_size_by_deletes(self.rnd(4) != 0);
            p.set_target_search_concurrency(1 + self.rnd(4))?;
            if self.rnd(3) == 0 {
                p.set_max_merge_docs(1 + self.rnd(5000));
            }
            Arc::new(p)
        };
        policy.set_no_cfs_ratio(self.pick(&[0.0, 0.1, 1.0]))?;
        if self.rnd(2) == 0 {
            policy.set_max_cfs_segment_size_mb(self.pick(&[1.0, 50.0]))?;
        }
        Ok(match self.rnd(8) {
            0 => Arc::new(FilterMergePolicy::new(policy)),
            1 => Arc::new(OneMergeWrappingMergePolicy::new(policy, Arc::new(|m| m))),
            2 => Arc::new(SoftDeletesRetentionMergePolicy::new(
                "soft",
                Arc::new(|| Arc::new(MatchAllDocsQuery::instance()) as _),
                policy,
            )),
            3 => Arc::new(ForceMergePolicy::new(policy)),
            4 if self.rnd(4) == 0 => NoMergePolicy::instance(),
            _ => policy,
        })
    }
}

/// The lines of one run.
#[derive(Clone, Default)]
struct Output(Arc<Mutex<Vec<String>>>);

impl Output {
    fn print(&self, text: &str) {
        let mut lines = self.0.lock().unwrap();
        lines.extend(text.split('\n').map(str::to_string));
    }

    /// `MergePolicyParity.print`.
    fn spec(&self, op: &str, spec: Option<MergeSpecification>) {
        let Some(spec) = spec else {
            self.print(&format!("{op} null"));
            return;
        };
        self.print(&format!("{op} {spec}"));
        for merge in &spec.merges {
            self.print(&format!("  docs {}", merge.total_num_docs()));
        }
    }
}

impl InfoStream for Output {
    fn java_class_name(&self) -> &'static str {
        "MergePolicyParity$1$1"
    }
    fn message(&self, component: &str, message: &str) {
        self.print(&format!("{component} {message}"));
    }
    fn is_enabled(&self, _component: &str) -> bool {
        true
    }
    fn close(&self) {}
}

/// A directory that only knows the length of its files, which ends the name.
struct Lengths;

const UNUSED: &str = "a merge policy only asks for file lengths";

impl Directory for Lengths {
    fn file_length(&self, name: &str) -> Result<i64> {
        let (_, length) = name.rsplit_once('.').expect("a length in the name");
        Ok(length.parse().expect("a length in the name"))
    }
    fn list_all(&self) -> Result<Vec<String>> {
        unreachable!("{UNUSED}")
    }
    fn delete_file(&self, _: &str) -> Result<()> {
        unreachable!("{UNUSED}")
    }
    fn create_output(&self, _: &str, _: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
        unreachable!("{UNUSED}")
    }
    fn create_temp_output(
        &self,
        _: &str,
        _: &str,
        _: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        unreachable!("{UNUSED}")
    }
    fn sync(&self, _: &[&str]) -> Result<()> {
        unreachable!("{UNUSED}")
    }
    fn sync_metadata(&self) -> Result<()> {
        unreachable!("{UNUSED}")
    }
    fn rename(&self, _: &str, _: &str) -> Result<()> {
        unreachable!("{UNUSED}")
    }
    fn open_input(&self, _: &str, _: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
        unreachable!("{UNUSED}")
    }
    fn obtain_lock(&self, _: &str) -> Result<Box<dyn Lock>> {
        unreachable!("{UNUSED}")
    }
    fn close(&self) -> Result<()> {
        Ok(())
    }
    fn get_pending_deletions(&self) -> Result<HashSet<String>> {
        Ok(HashSet::new())
    }
}

struct Context {
    deletes: HashMap<String, i32>,
    merging: HashSet<String>,
    out: Output,
}

impl MergeContext for Context {
    fn num_deletes_to_merge(&self, info: &SegmentCommitInfo) -> Result<i32> {
        Ok(self.deletes[&info.info.name])
    }
    fn num_deleted_docs(&self, info: &SegmentCommitInfo) -> Result<i32> {
        Ok(self.deletes[&info.info.name])
    }
    fn get_merging_segments(&self) -> HashSet<String> {
        self.merging.clone()
    }
    fn get_info_stream(&self) -> Arc<dyn InfoStream> {
        Arc::new(self.out.clone())
    }
}

/// `MergePolicyParity.run`.
fn run(seed: i64, out: &Output) -> Result<()> {
    let mut r = Random { seed, calls: 0 };
    let policy = r.policy()?;
    out.print(&format!("case {seed} {policy}"));
    let mut infos = SegmentInfos::new(i32::from(Version::LATEST.major))?;
    let mut context = Context {
        deletes: HashMap::new(),
        merging: HashSet::new(),
        out: out.clone(),
    };
    let mut to_merge = HashMap::new();
    let count = if r.rnd(4) == 0 { r.rnd(4) } else { r.rnd(40) };
    let deleting = r.rnd(4);
    let merging_one_in = if r.rnd(2) == 0 { 0 } else { 8 };
    let all = r.rnd(2) == 0;
    for i in 0..count {
        let digit = char::from_digit(i as u32 % 36, 36).unwrap();
        let name = if i < 36 {
            format!("_{digit}")
        } else {
            format!("_1{digit}")
        };
        let bound = [10, 1000, 100_000][r.rnd(3) as usize];
        let max_doc = 1 + r.rnd(bound);
        let bytes = (1i64 << (10 + r.rnd(21))) + i64::from(r.rnd(1000));
        let compound = r.rnd(2) == 0;
        let pending = if r.rnd(4) < deleting {
            if r.rnd(8) == 0 {
                max_doc
            } else {
                r.rnd(max_doc + 1)
            }
        } else {
            0
        };
        let committed = if pending == 0 { 0 } else { r.rnd(pending + 1) };
        let info = SegmentInfo::new(
            Arc::new(Lengths),
            Version::LATEST,
            Some(Version::LATEST),
            name.clone(),
            max_doc,
            compound,
            false,
            Arc::new(Lucene104Codec::new()),
            HashMap::new(),
            [0; 16],
            HashMap::new(),
            None,
        )?;
        info.set_files([format!("{name}.{bytes}")])?;
        let info = SegmentCommitInfo::new(info, committed, 0, -1, -1, -1, [0; 16])?;
        infos.add(info)?;
        context.deletes.insert(name.clone(), pending);
        if merging_one_in != 0 && r.rnd(merging_one_in) == 0 {
            context.merging.insert(name.clone());
        }
        if all || r.rnd(8) != 0 {
            to_merge.insert(name, r.rnd(2) == 0);
        }
    }
    let spec = policy.find_merges(MergeTrigger::SegmentFlush, &infos, &context)?;
    out.spec("natural", spec);
    let spec = policy.find_full_flush_merges(MergeTrigger::Commit, &infos, &context)?;
    out.spec("fullFlush", spec);
    let max = r.pick(&[1.0, 2.0, 5.0, f64::from(i32::MAX)]) as i32;
    let spec = policy.find_forced_merges(&infos, max, &to_merge, &context)?;
    out.spec(&format!("forced {max}"), spec);
    let spec = policy.find_forced_deletes_merges(&infos, &context)?;
    out.spec("deletes", spec);
    for info in infos.iter() {
        let compound = policy.use_compound_file(&infos, info, &context)?;
        out.print(&format!("cfs {compound}"));
    }
    Ok(())
}

/// Sorts the entries of `segmentsToMerge` and drops the identity hashes.
fn normalised(line: &str) -> String {
    if let Some(start) = line.find("oMerge={") {
        let start = start + "oMerge={".len();
        let end = line.rfind('}').expect("a closed map");
        let mut entries: Vec<&str> = line[start..end].split(", ").collect();
        entries.sort_unstable();
        return format!("{}{}{}", &line[..start], entries.join(", "), &line[end..]);
    }
    if !line.starts_with("MP eligible=[") {
        return line.to_string();
    }
    line.split(", ")
        .map(|entry| match entry.split_once('@') {
            Some((class, hash)) if hash.ends_with(']') => format!("{class}@]"),
            Some((class, _)) => format!("{class}@"),
            None => entry.to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[test]
fn merge_policies_choose_and_log_as_lucene_does() {
    let work =
        std::env::temp_dir().join(format!("rucene-merge-policy-parity-{}", std::process::id()));
    std::fs::create_dir_all(&work).unwrap();
    let source = work.join("MergePolicyParity.java");
    std::fs::write(&source, SOURCE).unwrap();
    let jars = [
        "lucene-core",
        "lucene-codecs",
        "lucene-test-framework",
        "randomizedtesting-runner",
        "junit",
        "hamcrest",
    ]
    .map(|artifact| jvm_fixture::jar(jvm_fixture::LUCENE_10_6_1, artifact));
    let output = jvm_fixture::launch(
        Command::new("java")
            .current_dir(&work)
            .args(["-XX:+UnlockDiagnosticVMOptions", "-XX:-UseLibmIntrinsic"])
            .args(["-ea:org.apache.lucene...", "-Xmx1g", "-cp"])
            .arg(std::env::join_paths(jars).unwrap())
            .arg(&source)
            .arg(CASES.to_string()),
    )
    .output()
    .expect("a JDK 25 is required");
    let _ = std::fs::remove_dir_all(&work);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let java = String::from_utf8(output.stdout).unwrap();

    let out = Output::default();
    for seed in 0..CASES {
        run(seed, &out).unwrap();
    }
    let rust = out.0.lock().unwrap();
    let mut case = "";
    let mut lines = 0;
    for (lucene, rucene) in java.lines().zip(rust.iter()) {
        if lucene.starts_with("case ") {
            case = lucene;
        }
        lines += 1;
        assert_eq!(
            normalised(rucene),
            normalised(lucene),
            "line {lines} of {case}: Rucene left, Lucene right"
        );
    }
    assert_eq!(rust.len(), java.lines().count(), "the number of lines");
    for expected in [
        "  add merge 0 to ",
        "forced",
        "deletes MergeSpec:",
        " [merging]",
    ] {
        assert!(
            rust.iter().any(|line| line.contains(expected)),
            "no case reached {expected:?}"
        );
    }
    println!("{lines} lines of {CASES} cases are Lucene's");
}

/// A one-segment reader of `documents` documents, the first with the
/// doc-values field `soft`, and no deletion.
fn segment_without_deletes(documents: i32) -> (Arc<dyn CodecReader>, SegmentCommitInfo) {
    let config = IndexWriterConfig::new();
    config
        .set_merge_policy(Some(NoMergePolicy::instance()))
        .unwrap();
    config.set_max_buffered_docs(100).unwrap();
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let writer = IndexWriter::new(dir, config).unwrap();
    for i in 0..documents {
        let mut doc = Document::new();
        if i == 0 {
            doc.add(NumericDocValuesField::new("soft", 1));
        }
        writer.add_document(&doc).unwrap();
    }
    let reader = directory_reader::open_with_writer(&*writer).unwrap();
    let leaves = Arc::clone(&reader).leaves().unwrap();
    assert_eq!(leaves.len(), 1);
    let leaf = leaves[0].leaf_reader();
    let info = leaf.as_segment_reader().unwrap().get_segment_info().clone();
    (leaf.as_codec_reader().unwrap(), info)
}

/// The deletions of the merged reader itself decide whether the retention
/// query runs (`SoftDeletesRetentionMergePolicy.java:59-65`): over a reader
/// without any, the documents the wrapped merge hides stay hidden.
#[test]
fn retention_ignores_deletions_the_wrapped_merge_adds() {
    let (reader, info) = segment_without_deletes(3);
    assert!(reader.get_live_docs().is_none());
    let hiding = OneMergeWrappingMergePolicy::new(
        Arc::new(LogMergePolicy::by_doc_count()),
        Arc::new(|mut merge: OneMerge| {
            merge.set_wrap_for_merge(Arc::new(|reader| {
                let mut live = FixedBitSet::new(3);
                live.set(1);
                live.set(2);
                Ok(Arc::new(FilterCodecReader::wrap_live_docs(
                    reader,
                    Some(Arc::new(live)),
                    2,
                )))
            }));
            merge
        }),
    );
    let policy = SoftDeletesRetentionMergePolicy::new(
        "soft",
        Arc::new(|| Arc::new(MatchAllDocsQuery::instance()) as _),
        Arc::new(hiding),
    );
    let mut infos = SegmentInfos::new(i32::from(Version::LATEST.major)).unwrap();
    let name = info.info.name.clone();
    infos.add(info).unwrap();
    let context = Context {
        deletes: HashMap::from([(name, 1)]),
        merging: HashSet::new(),
        out: Output::default(),
    };
    let spec = policy.find_forced_deletes_merges(&infos, &context);
    let spec = spec.unwrap().unwrap();
    let wrapped = spec.merges[0].wrap_for_merge(reader).unwrap();
    assert_eq!(wrapped.num_docs(), 2);
}

/// `assert numDeletesToMerge >= 0 : "numDeletesToMerge: " + numDeletesToMerge`
/// (`SoftDeletesRetentionMergePolicy.java`).
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "numDeletesToMerge: -1")]
fn retention_names_a_negative_number_of_deletes() {
    let (reader, info) = segment_without_deletes(1);
    // One soft deletion, which the reader does not hold: the retention query
    // is not run and the wrapped policy's answer is checked.
    let info = SegmentCommitInfo::new(info.info, 0, 1, -1, -1, -1, [0; 16]).unwrap();
    let policy = SoftDeletesRetentionMergePolicy::new(
        "soft",
        Arc::new(|| Arc::new(MatchAllDocsQuery::instance()) as _),
        Arc::new(LogMergePolicy::by_doc_count()),
    );
    let _ = policy.num_deletes_to_merge_with_reader(&info, -1, &mut || Ok(Arc::clone(&reader)));
}
