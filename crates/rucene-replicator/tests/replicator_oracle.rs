/*
 * Licensed to the Apache Software Foundation (ASF) under one or more
 * contributor license agreements.  See the NOTICE file distributed with
 * this work for additional information regarding copyright ownership.
 * The ASF licenses this file to You under the Apache License, Version 2.0
 * (the "License"); you may not use this file except in compliance with
 * the License.  You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! The oracle of `lucene/replicator` (rmp #798): each scenario of
//! `ReplicatorOracle.java` and Rucene, from one seed, print the same values,
//! messages and exceptions.
//!
//! The contract is the class comment of
//! `tests/fixtures/sprint17-oracle/ReplicatorOracle.java`: each function here
//! named after a method of that program repeats it statement by statement, with
//! the same draws in the same order and the same masks.
//!
//! The names of the node types are those of the Java classes, because
//! `Node.toString()` prints the simple class name. Every scenario runs in a
//! thread named `oracle`, whose name the nodes print.

#[path = "../../../tests/sprint17_oracle/mod.rs"]
mod sprint17_oracle;

use std::cell::RefCell;
use std::cmp::Ordering as CmpOrdering;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::{Display, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once, Weak};

use randomizedtesting::jdk::random::{JdkRandom, Random};
use rucene::analysis::standard::StandardAnalyzer;
use rucene::document::{Document, Store, StringField, TextField};
use rucene::error::{LuceneError, Result};
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::merge_policy::{LogMergePolicy, MergePolicy, NoMergePolicy};
use rucene::index::merge_scheduler::SerialMergeScheduler;
use rucene::index::{SegmentCommitInfo, SegmentInfos, Term, WRITE_LOCK_NAME};
use rucene::search::MatchAllDocsQuery;
use rucene::store::{
    BufferedChecksumIndexInput, ByteBuffersDataInput, ByteBuffersDirectory, ByteBuffersIndexInput,
    Directory, FSDirectory, FilterDirectory, FilterIndexInput, IOContext, IndexInput, IndexOutput,
    Lock, DEFAULT_IO_CONTEXT,
};
use rucene::util::java_collections::JavaHashMap;
use rucene::util::print_stream::{ByteArrayPrintStream, PrintStream};
use rucene::util::{nano_time, StringHelper, Version};
use rucene_replicator::jdk::{
    collection_to_string, java_class_name, java_message, java_to_string, set_current_thread_name,
    try_finally,
};
use rucene_replicator::nrt::node::{
    bytes_to_string, node_message, node_message_with_id, GLOBAL_START_NS,
};
use rucene_replicator::nrt::{
    copy_job, primary_node, replica_node, CopyJob, CopyJobCore, CopyOneFile, CopyState,
    FileMetaData, FileMetaDataMap, Node, NodeCore, OnceDone, PrimaryNode, PrimaryNodeCore,
    ReplicaNode, ReplicaNodeCore,
};
use sprint17_oracle::{corpus, Module, WorkDir};

const SEED: i64 = 0x0798_0001;

/// Two seeds whose first `nextBoolean()`, the `useCompoundFile` of the
/// scenarios that draw it, is `true` and `false`.
const CFS_SEEDS: [i64; 2] = [0x0798_0001, -0x0798_0001];

// ---------------------------------------------------------------------------
// Shared by the scenarios
// ---------------------------------------------------------------------------

/// The `PrintStream out` of the Java program.
#[derive(Default)]
struct Out(RefCell<String>);

impl Out {
    /// `out.println(line)`.
    fn println(&self, line: impl Display) {
        writeln!(self.0.borrow_mut(), "{line}").expect("INVARIANT: a String accepts every write");
    }
}

/// `ReplicatorOracle.main`: runs `scenario` in a thread named `oracle` with
/// `new Random(seed)` and returns what it prints.
fn rust_side(
    seed: i64,
    scenario: impl FnOnce(&dyn Random, &Out) -> Result<()> + Send + 'static,
) -> String {
    static START: Once = Once::new();
    sprint17_oracle::pin_tests_seed();
    START.call_once(|| GLOBAL_START_NS.store(nano_time(), Ordering::Relaxed));
    let thread = std::thread::Builder::new()
        .name("oracle".to_string())
        .spawn(move || {
            let out = Out::default();
            if let Err(e) = scenario(&JdkRandom::new(seed), &out) {
                panic!("{} after:\n{}", java_to_string(&e), out.0.borrow());
            }
            out.0.into_inner()
        })
        .expect("spawn the oracle thread");
    thread
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// A new directory, with symbolic links resolved, removed on drop.
struct Scratch {
    _work: WorkDir,
    path: PathBuf,
}

fn scratch() -> Scratch {
    let work = WorkDir::new("replicator-oracle");
    let path = work
        .path()
        .canonicalize()
        .expect("resolve the work directory");
    Scratch { _work: work, path }
}

/// `FSDirectory.open(path)`.
fn open_dir(path: &Path) -> Result<Arc<dyn Directory>> {
    Ok(Arc::new(FSDirectory::open(path)?))
}

fn config(cfs: bool, merges: bool) -> Result<IndexWriterConfig> {
    let iwc = IndexWriterConfig::with_analyzer(Some(Arc::new(StandardAnalyzer::new())));
    iwc.set_codec(rucene::codecs::lookup("Lucene104")?)?;
    iwc.set_merge_scheduler(Some(Arc::new(SerialMergeScheduler::new())))?;
    iwc.set_max_buffered_docs(1000)?;
    iwc.set_max_full_flush_merge_wait_millis(0);
    iwc.set_use_compound_file(cfs)?;
    if merges {
        let policy = LogMergePolicy::by_doc_count();
        policy.set_merge_factor(3)?;
        policy.set_no_cfs_ratio(if cfs { 1.0 } else { 0.0 })?;
        iwc.set_merge_policy(Some(Arc::new(policy)))?;
    } else {
        iwc.set_merge_policy(Some(NoMergePolicy::instance()))?;
    }
    Ok(iwc)
}

fn doc(r: &dyn Random, docid: i32) -> Result<Document> {
    let mut doc = Document::new();
    doc.add(StringField::new("docid", docid.to_string(), Store::YES)?);
    let words = 3 + r.next_int_bound(10);
    doc.add(TextField::new(
        "body",
        corpus::text(r, words as usize),
        Store::NO,
    )?);
    if r.next_int_bound(4) == 0 {
        doc.add(StringField::new("marker", "marker".to_string(), Store::NO)?);
    }
    Ok(doc)
}

/// Adds `count` documents, whose ids start at `first`.
fn add(writer: &IndexWriter, r: &dyn Random, first: i32, count: i32) -> Result<()> {
    for i in 0..count {
        writer.add_document(&doc(r, first + i)?)?;
    }
    Ok(())
}

fn docid(id: i32) -> Term {
    Term::from_text("docid", &id.to_string())
}

/// Runs `action` and prints its exception, or `ok`.
fn attempt(out: &Out, log: &Log, what: &str, action: impl FnOnce() -> Result<()>) {
    let result = match action() {
        Ok(()) => "ok".to_string(),
        Err(e) => {
            let class = java_class_name(&e);
            // `getSimpleName()`.
            let class = class.rsplit(['.', '$']).next().unwrap_or(&class);
            let message = java_message(&e).unwrap_or_else(|| "null".to_string());
            format!("{class}: {}", log.mask(&message))
        }
    };
    out.println(format_args!("{what}: {result}"));
}

/// `TreeMap.toString()`.
fn sorted_map<K: Ord + Display, V: Display>(entries: impl IntoIterator<Item = (K, V)>) -> String {
    let entries: BTreeMap<K, V> = entries.into_iter().collect();
    let entries: Vec<String> = entries.iter().map(|(k, v)| format!("{k}={v}")).collect();
    format!("{{{}}}", entries.join(", "))
}

/// `TreeSet.toString()`.
fn sorted_set<T: Ord + Display>(elements: impl IntoIterator<Item = T>) -> String {
    collection_to_string(elements.into_iter().collect::<BTreeSet<T>>())
}

/// `String.valueOf(object)`.
fn or_null(object: Option<impl Display>) -> String {
    object.map_or_else(|| "null".to_string(), |object| object.to_string())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn parse_hex(text: &str) -> Vec<u8> {
    assert_eq!(text.len() % 2, 0, "whole bytes");
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).expect("hexadecimal"))
        .collect()
}

// ---------------------------------------------------------------------------
// The masks
// ---------------------------------------------------------------------------

/// The length of the longest prefix of `text` whose bytes `accept` takes.
fn span(text: &str, accept: impl Fn(u8) -> bool) -> usize {
    text.bytes().take_while(|&b| accept(b)).count()
}

/// The rest of `text` after `\d+\.\d{places}`.
fn after_decimal(text: &str, places: usize) -> Option<&str> {
    let digits = span(text, |b| b.is_ascii_digit());
    let rest = text[digits..].strip_prefix('.')?;
    (digits > 0 && span(rest, |b| b.is_ascii_digit()) >= places).then(|| &rest[places..])
}

/// `text.replaceAll(…)`: at each occurrence of `anchor`, `replace` gets the
/// text after it and returns what stands for the match and the rest to scan,
/// or `None` where the pattern does not match.
fn replace_after<'a>(
    text: &'a str,
    anchor: &str,
    replace: impl Fn(&'a str) -> Option<(String, &'a str)>,
) -> String {
    let mut masked = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(anchor) {
        let after = &rest[at + anchor.len()..];
        masked.push_str(&rest[..at]);
        if let Some((replacement, tail)) = replace(after) {
            masked.push_str(&replacement);
            rest = tail;
        } else {
            masked.push_str(anchor);
            rest = after;
        }
    }
    masked.push_str(rest);
    masked
}

/// `\S+` before a white space, and the rest from it.
fn token(text: &str) -> (&str, &str) {
    text.split_at(text.find(char::is_whitespace).unwrap_or(text.len()))
}

/// Where `.*` ends: the end of the line.
fn line_end(text: &str) -> usize {
    text.find('\n').unwrap_or(text.len())
}

/// The stream of the nodes, printed with the masks of the Java program.
struct Log {
    stream: Arc<ByteArrayPrintStream>,
    roots: RefCell<Vec<String>>,
}

impl Log {
    fn new() -> Self {
        Self {
            stream: Arc::new(ByteArrayPrintStream::new()),
            roots: RefCell::default(),
        }
    }

    /// `log.stream`, as a node takes it.
    fn stream(&self) -> Option<Arc<dyn PrintStream>> {
        Some(Arc::clone(&self.stream) as Arc<dyn PrintStream>)
    }

    /// Registers a directory to print as `<dir>`.
    fn root(&self, path: &Path) {
        self.roots.borrow_mut().push(path.display().to_string());
    }

    fn mask(&self, text: &str) -> String {
        let mut text = text.to_string();
        for root in self.roots.borrow().iter() {
            text = text.replace(root, "<dir>");
        }
        // `@[0-9a-f]+`
        let text = replace_after(&text, "@", |after| {
            let digits = span(after, |b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            (digits > 0).then(|| ("@<hash>".to_string(), &after[digits..]))
        });
        // `took \d+\.\d{3}(s| sec)`
        let text = replace_after(&text, "took ", |after| {
            let rest = after_decimal(after, 3)?;
            ["s", " sec"]
                .iter()
                .find_map(|unit| Some((format!("took <t>{unit}"), rest.strip_prefix(unit)?)))
        });
        // `(took <t>s for )\d+(\.\d)? (b|KB|MB|GB)`
        let text = replace_after(&text, "took <t>s for ", |after| {
            let digits = span(after, |b| b.is_ascii_digit());
            if digits == 0 {
                return None;
            }
            let rest = after_decimal(after, 1).unwrap_or(&after[digits..]);
            [" b", " KB", " MB", " GB"]
                .iter()
                .find_map(|unit| Some(("took <t>s for <n>".to_string(), rest.strip_prefix(unit)?)))
        });
        // `, \d+\.\d{3}ms\]`
        let text = replace_after(&text, ", ", |after| {
            let rest = after_decimal(after, 3)?.strip_prefix("ms]")?;
            Some((", <t>ms]".to_string(), rest))
        });
        // `(file \S+\.si(?:_\S+)? has length=).*`
        let text = replace_after(&text, "file ", |after| {
            let (name, rest) = token(after);
            let is_si = name.match_indices(".si").any(|(at, si)| {
                let suffix = &name[at + si.len()..];
                at > 0 && (suffix.is_empty() || (suffix.starts_with('_') && suffix.len() > 1))
            });
            let rest = rest.strip_prefix(" has length=").filter(|_| is_si)?;
            Some((
                format!("file {name} has length=<n>"),
                &rest[line_end(rest)..],
            ))
        });
        // `(file \S+\.si: start copying .* length=).*` and
        // `(file \S+\.si: done copying \[)[^,]*`
        let text = replace_after(&text, "file ", |after| {
            let (name, rest) = token(after);
            if !name.ends_with(".si:") || name == ".si:" {
                return None;
            }
            let (line, tail) = rest.split_at(line_end(rest));
            if line.starts_with(" start copying ") {
                let length = line.rfind(" length=")? + " length=".len();
                return Some((format!("file {name}{}<n>", &line[..length]), tail));
            }
            let copied = rest.strip_prefix(" done copying [")?;
            let end = copied.find(',').unwrap_or(copied.len());
            Some((format!("file {name} done copying [<n>"), &copied[end..]))
        });
        sort_lists(&text)
    }

    /// Prints, masked, what the nodes printed since the last call.
    fn drain(&self, out: &Out) {
        let bytes = std::mem::take(&mut *self.stream.buffer().lock().expect("the log"));
        let text = String::from_utf8(bytes).expect("the nodes print UTF-8");
        if text.is_empty() {
            return;
        }
        let text = text.strip_suffix('\n').unwrap_or(&text);
        let mut records: Vec<String> = Vec::new();
        let mut skip = false;
        for line in text.split('\n') {
            if let Some(message) = after_times(line) {
                let record = self.mask(message);
                skip = [
                    "] IWC:",
                    "] exc on init:",
                    "] exc on start:",
                    "] init: exception",
                ]
                .iter()
                .any(|end| record.ends_with(end));
                records.push(format!("log <t>:{record}"));
            } else if !skip {
                let more = format!("log+ {}", self.mask(line));
                match records.last_mut() {
                    None => records.push(more),
                    Some(last) => {
                        last.push('\n');
                        last.push_str(&more);
                    }
                }
            }
        }

        let mut i = 0;
        while i < records.len() {
            let kind = kind(&records[i]);
            let mut end = i + 1;
            while kind.is_some() && end < records.len() && kind == self::kind(&records[end]) {
                end += 1;
            }
            let mut run = records[i..end].to_vec();
            run.sort();
            if kind == Some("pendingCopies") {
                run.dedup();
            }
            for record in run {
                out.println(record);
            }
            i = end;
        }
    }
}

/// `Log.TIMES`: the rest of a line that starts with the two times, in the
/// format and width of `%5.3fs %5.1fs:`.
fn after_times(line: &str) -> Option<&str> {
    let second = after_decimal(line, 3)?.strip_prefix("s ")?;
    let spaces = span(second, |b| b == b' ');
    let digits = span(&second[spaces..], |b| b.is_ascii_digit());
    if !matches!((spaces, digits), (2, 1) | (1, 2) | (0, 3..)) {
        return None;
    }
    after_decimal(&second[spaces..], 1)?.strip_prefix("s:")
}

/// `Log.LIST`: sorts the elements of each printed list or map that holds no
/// other, except where one is a masked duration.
fn sort_lists(text: &str) -> String {
    let mut sorted = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find(['[', '{']) {
        let (before, body) = rest.split_at(open + 1);
        sorted.push_str(before);
        rest = body;
        let Some(end) = body.find(['[', ']', '{', '}']) else {
            break;
        };
        let content = &body[..end];
        if !body[end..].starts_with([']', '}']) || !content.contains(", ") {
            continue;
        }
        // `String.split` drops the empty strings at the end.
        let mut elements: Vec<&str> = content.split(", ").collect();
        while elements.last().is_some_and(|element| element.is_empty()) {
            elements.pop();
        }
        if !content.contains("<t>") {
            elements.sort_unstable();
        }
        sorted.push_str(&elements.join(", "));
        sorted.push_str(&body[end..=end]);
        rest = &body[end + 1..];
    }
    sorted.push_str(rest);
    sorted
}

/// `Log.kind`: the kind of a message printed once per file, in hash order
/// (`Log.PER_FILE`), or of the message a closing primary repeats.
fn kind(record: &str) -> Option<&'static str> {
    if record.contains("] pendingCopies: ") {
        return Some("pendingCopies");
    }
    record.match_indices("] ").find_map(|(at, bracket)| {
        let message = &record[at + bracket.len()..];
        if let Some(after) = message.strip_prefix("file ") {
            let (name, rest) = token(after);
            if !name.is_empty() && rest.starts_with(" has length=") {
                return Some(" has length=");
            }
            if name.len() > 1 && name.ends_with(':') && rest.starts_with(" will copy [") {
                return Some(": will copy [");
            }
        }
        [
            "removing unreferenced file ",
            "will delete new file ",
            "will delete unknown file ",
        ]
        .into_iter()
        .find(|kind| {
            message
                .strip_prefix(kind)
                .is_some_and(|rest| rest.starts_with('"'))
        })
    })
}

// ---------------------------------------------------------------------------
// The values
// ---------------------------------------------------------------------------

/// Prints `infos`: one line, then one line per segment and one for its files.
fn infos(out: &Out, infos: &SegmentInfos, ids: bool) -> Result<()> {
    let id = if ids {
        format!(" id={}", StringHelper::id_to_string(Some(&infos.id())))
    } else {
        String::new()
    };
    out.println(format_args!(
        "infos version={} gen={} lastGen={} counter={} created={} lucene={} minSegment={} \
         size={} totalMaxDoc={} userData={}{id}",
        infos.version(),
        infos.generation(),
        infos.last_generation(),
        infos.counter,
        infos.index_created_version_major(),
        infos.commit_lucene_version(),
        or_null(infos.min_segment_lucene_version()),
        infos.size(),
        infos.total_max_doc()?,
        sorted_map(infos.user_data().iter()),
    ));
    out.println(format_args!("infos toString {infos}"));
    for info in infos.iter() {
        out.println(format_args!(
            "segment {info} maxDoc={} delCount={} softDelCount={} delGen={} fieldInfosGen={} \
             docValuesGen={} cfs={} blocks={} codec={} version={} minVersion={} sort={} \
             attributes={} source={}",
            info.info.max_doc()?,
            info.get_del_count(),
            info.get_soft_del_count(),
            info.get_del_gen(),
            info.get_field_infos_gen(),
            info.get_doc_values_gen(),
            info.info.get_use_compound_file(),
            info.info.get_has_blocks(),
            info.info
                .codec()
                .ok_or_else(LuceneError::null_pointer)?
                .name(),
            info.info.version(),
            or_null(info.info.min_version()),
            or_null(info.info.index_sort()),
            sorted_map(info.info.get_attributes()),
            or_null(info.info.get_diagnostics().get("source")),
        ));
        out.println(format_args!("  files {}", sorted_set(info.files()?)));
        if ids {
            let diagnostics = info.info.get_diagnostics();
            out.println(format_args!(
                "  id={} commitId={} diagnostics={}",
                StringHelper::id_to_string(Some(&info.info.id())),
                StringHelper::id_to_string(Some(&info.id())),
                sorted_map(diagnostics.iter().map(|(key, value)| {
                    let value = if key == "timestamp" { "<t>" } else { value };
                    (key, value)
                })),
            ));
        }
    }
    Ok(())
}

/// `ReplicaNode.toIndexInput` and the read that follows it.
fn decode(dir: &Arc<dyn Directory>, infos_bytes: &[u8], gen: i64) -> Result<SegmentInfos> {
    let mut input = BufferedChecksumIndexInput::new(Box::new(ByteBuffersIndexInput::new(
        ByteBuffersDataInput::new(vec![infos_bytes.to_vec()])?,
        "SegmentInfos",
    )));
    SegmentInfos::read_commit_input(
        Arc::clone(dir),
        &mut input,
        gen,
        Version::MIN_SUPPORTED_MAJOR,
    )
}

/// The searching version of `node` and the number of documents it finds.
fn searching(node: &dyn Node) -> Result<String> {
    let mgr = node
        .get_searcher_manager()
        .ok_or_else(LuceneError::null_pointer)?;
    let searcher = mgr.acquire()?;
    try_finally(
        || {
            Ok(format!(
                "searching version={} hits={}",
                node.get_current_searching_version()?,
                searcher
                    .searcher()
                    .count(Arc::new(MatchAllDocsQuery::instance()))?
            ))
        },
        || mgr.release(Arc::clone(&searcher)),
    )
}

/// Logs one message in the node's present state, then drains the log.
fn probe(out: &Out, log: &Log, node: &dyn Node, step: &str) {
    node.message(&format!("probe {step}"));
    log.drain(out);
    out.println(format_args!(
        "step {step} node={} name={} closed={} verbose={}",
        node.to_java_string(),
        node.name(),
        node.is_closed(),
        node.is_verbose_files()
    ));
}

/// [`probe`], then the values of the primary and of its copy state.
fn values(out: &Out, log: &Log, node: &OraclePrimary, step: &str) -> Result<()> {
    probe(out, log, node, step);
    out.println(format_args!(
        "primaryGen={} lastCommitVersion={} copyStateVersion={} {}",
        node.get_primary_gen(),
        node.get_last_commit_version()?,
        node.get_copy_state_version()?,
        searching(node)?
    ));
    let state = node.get_copy_state()?;
    try_finally(
        || {
            print_copy_state(out, &state)?;
            let decoded = decode(node.get_directory(), state.infos_bytes(), state.gen())?;
            infos(out, &decoded, false)
        },
        || node.release_copy_state(&state),
    )?;
    log.drain(out);
    Ok(())
}

/// `ReplicatorOracle.copyState`.
fn print_copy_state(out: &Out, state: &CopyState) -> Result<()> {
    out.println(format_args!(
        "{state} version={} gen={} primaryGen={} infosBytes.length={} completedMergeFiles={}",
        state.version(),
        state.gen(),
        state.primary_gen(),
        state.infos_bytes().len(),
        sorted_set(state.completed_merge_files().iter()),
    ));
    let files: BTreeMap<_, _> = state.files().iter().collect();
    for (name, meta_data) in files {
        let meta_data = meta_data.as_ref().ok_or_else(LuceneError::null_pointer)?;
        let length = if name.ends_with(".si") {
            "<n>".to_string()
        } else {
            meta_data.length().to_string()
        };
        out.println(format_args!(
            "  file {name} length={length} header.length={} footer.length={}",
            meta_data.header().len(),
            meta_data.footer().len()
        ));
    }
    Ok(())
}

fn list(out: &Out, dir: &dyn Directory) -> Result<()> {
    out.println(format_args!(
        "directory {}",
        collection_to_string(dir.list_all()?)
    ));
    Ok(())
}

// ---------------------------------------------------------------------------
// The nodes
// ---------------------------------------------------------------------------

struct OraclePrimary {
    core: PrimaryNodeCore,
}

impl OraclePrimary {
    fn new(
        writer: Arc<IndexWriter>,
        id: i32,
        primary_gen: i64,
        force_primary_version: i64,
        stream: Option<Arc<dyn PrintStream>>,
    ) -> Result<Arc<Self>> {
        let node = Arc::new(Self {
            core: PrimaryNodeCore::new(writer, id, primary_gen, None, stream),
        });
        let this: Arc<dyn PrimaryNode> = Arc::clone(&node) as _;
        primary_node::init(&this, force_primary_version)?;
        Ok(node)
    }

    fn writer(&self) -> &IndexWriter {
        &self.core.writer
    }
}

impl Node for OraclePrimary {
    fn node_core(&self) -> &NodeCore {
        self.core.node()
    }

    fn commit(&self) -> Result<()> {
        primary_node::commit(self)
    }

    fn is_closed(&self) -> bool {
        primary_node::is_closed(self)
    }

    fn close(&self) -> Result<()> {
        primary_node::close(self)
    }
}

impl PrimaryNode for OraclePrimary {
    fn primary_core(&self) -> &PrimaryNodeCore {
        &self.core
    }

    fn pre_copy_merged_segment_files(
        &self,
        info: &SegmentCommitInfo,
        files: &FileMetaDataMap,
    ) -> Result<()> {
        self.message(&format!(
            "preCopyMergedSegmentFiles {info} files={}",
            collection_to_string(files.keys())
        ));
        Ok(())
    }
}

/// A replica that copies from a primary of this process, when
/// [`copy`](Self::copy) is called.
struct OracleReplica {
    core: ReplicaNodeCore,
    /// `this`, for the jobs.
    this: Weak<OracleReplica>,
    primary: Arc<OraclePrimary>,
    launched: Mutex<Option<Arc<dyn CopyJob>>>,
    /// Whether the next job that starts is replaced in `curNRTCopy`.
    replace_starting: AtomicBool,
}

impl OracleReplica {
    fn new(
        id: i32,
        dir: Arc<dyn Directory>,
        primary: &Arc<OraclePrimary>,
        stream: Option<Arc<dyn PrintStream>>,
    ) -> Result<Arc<Self>> {
        let node = Arc::new_cyclic(|this| Self {
            core: ReplicaNodeCore::new(id, dir, None, stream),
            this: Weak::clone(this),
            primary: Arc::clone(primary),
            launched: Mutex::new(None),
            replace_starting: AtomicBool::new(false),
        });
        let this: Arc<dyn ReplicaNode> = Arc::clone(&node) as _;
        replica_node::init(&this)?;
        Ok(node)
    }

    fn begin(&self, cur_primary_gen: i64) -> Result<()> {
        self.start(cur_primary_gen)
    }

    /// Runs the launched job, as the jobs thread of a real replica does.
    fn copy(&self) -> Result<()> {
        let job = self.launched.lock().expect("launched").take();
        let job = job.ok_or_else(LuceneError::null_pointer)?;
        job.run_blocking()?;
        let once_done = job.copy_job_core().once_done.as_ref();
        once_done.ok_or_else(LuceneError::null_pointer)?.run(&job)
    }

    /// Puts another started job, with the same `onceDone`, in `curNRTCopy`.
    fn replace(&self, starting: &LocalCopyJob) -> Result<()> {
        let other = self.new_copy_job(
            "replacement",
            None,
            self.node_core().last_file_meta_data.get(),
            true,
            starting.core.once_done.clone(),
        )?;
        other.start()?;
        self.core.cur_nrt_copy.set(Some(other));
        // The replaced job never runs, and the primary waits for its copy
        // state when it closes.
        let copy_state = starting.copy_state.as_ref();
        self.primary
            .release_copy_state(copy_state.ok_or_else(LuceneError::null_pointer)?)
    }
}

impl Node for OracleReplica {
    fn node_core(&self) -> &NodeCore {
        self.core.node()
    }

    fn commit(&self) -> Result<()> {
        replica_node::commit(self)
    }

    fn is_closed(&self) -> bool {
        replica_node::is_closed(self)
    }

    fn close(&self) -> Result<()> {
        replica_node::close(self)
    }
}

impl ReplicaNode for OracleReplica {
    fn replica_core(&self) -> &ReplicaNodeCore {
        &self.core
    }

    fn new_copy_job(
        &self,
        reason: &str,
        files: Option<FileMetaDataMap>,
        _prev_files: Option<FileMetaDataMap>,
        high_priority: bool,
        once_done: Option<Arc<dyn OnceDone>>,
    ) -> Result<Arc<dyn CopyJob>> {
        let (files, copy_state) = match files {
            Some(files) => (files, None),
            None => {
                let copy_state = self.primary.get_copy_state()?;
                (Arc::clone(copy_state.files()), Some(copy_state))
            }
        };
        let job = Arc::new(LocalCopyJob {
            core: CopyJobCore::new(
                reason,
                Some(files),
                &self.core.this()?,
                high_priority,
                once_done,
            ),
            copy_state,
            primary: Arc::clone(&self.primary),
            buffer: Arc::new(Mutex::new(vec![0; 1024])),
            replica: Weak::clone(&self.this),
        });
        copy_job::init(&*job)?;
        Ok(job)
    }

    fn launch(&self, job: Arc<dyn CopyJob>) -> Result<()> {
        self.message(&format!("launch {}", job.to_java_string()));
        *self.launched.lock().expect("launched") = Some(job);
        Ok(())
    }

    fn send_new_replica(&self) -> Result<()> {
        self.message("sendNewReplica");
        Ok(())
    }
}

/// Copies the files, in name order, straight from the directory of the
/// primary.
struct LocalCopyJob {
    core: CopyJobCore,
    copy_state: Option<Arc<CopyState>>,
    primary: Arc<OraclePrimary>,
    buffer: Arc<Mutex<Vec<u8>>>,
    /// `dest` as the class it is.
    replica: Weak<OracleReplica>,
}

impl LocalCopyJob {
    /// The `files` of the job, which [`OracleReplica`] always gives.
    fn files(&self) -> &FileMetaDataMap {
        self.core
            .files
            .as_ref()
            .expect("INVARIANT: newCopyJob gives the files")
    }
}

impl CopyJob for LocalCopyJob {
    fn copy_job_core(&self) -> &CopyJobCore {
        &self.core
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn compare_to(&self, other: &dyn CopyJob) -> CmpOrdering {
        self.core.ord.cmp(&other.copy_job_core().ord)
    }

    /// Without `ord`, which counts the jobs of the whole process.
    fn to_java_string(&self) -> String {
        format!(
            "LocalCopyJob({} files={})",
            self.core.reason,
            self.files().len()
        )
    }

    fn new_copy_one_file(&self, _current: &CopyOneFile) -> Arc<CopyOneFile> {
        panic!("no scenario replaces a running job")
    }

    fn start(&self) -> Result<()> {
        for (_, meta_data) in self.core.to_copy.get() {
            let meta_data = meta_data.ok_or_else(LuceneError::null_pointer)?;
            self.core
                .tot_bytes
                .with(|tot_bytes| *tot_bytes += meta_data.length());
        }
        self.core.dest()?.message(&format!(
            "start {} toCopy={}",
            self.to_java_string(),
            collection_to_string(self.get_file_names_to_copy())
        ));
        let replica = self.replica.upgrade();
        let replica = replica.ok_or_else(LuceneError::null_pointer)?;
        if replica.replace_starting.swap(false, Ordering::SeqCst) {
            replica.replace(self)?;
        }
        Ok(())
    }

    fn run_blocking(&self) -> Result<()> {
        let core = &self.core;
        let dest = core.dest()?;
        let mut sorted = core.to_copy.get();
        sorted.sort_by(|(a, _), (b, _)| a.cmp(b));
        for (name, meta_data) in sorted {
            let input = self
                .primary
                .get_directory()
                .open_input(&name, &*DEFAULT_IO_CONTEXT)?;
            let input = Arc::new(Mutex::new(FilterIndexInput::new(name.as_str(), input)));
            try_finally(
                || {
                    let current = Arc::new(CopyOneFile::new(
                        Arc::clone(&input) as _,
                        &dest,
                        &name,
                        meta_data,
                        Arc::clone(&self.buffer),
                    )?);
                    core.current.set(Some(Arc::clone(&current)));
                    while !current.visit()? {}
                    core.copied_files.with(|copied| {
                        copied.put(current.name.clone(), current.tmp_name.clone());
                    });
                    core.tot_bytes_copied
                        .with(|copied| *copied += current.get_bytes_copied());
                    core.current.set(None);
                    Ok(())
                },
                || input.lock().expect("the input").close(),
            )?;
        }
        if let Some(copy_state) = &self.copy_state {
            self.primary.release_copy_state(copy_state)?;
        }
        Ok(())
    }

    fn finish(&self) -> Result<()> {
        let dest = self.core.dest()?;
        let copied: BTreeMap<String, String> = self.core.copied_files.with(|copied| {
            copied
                .iter()
                .map(|(name, tmp_name)| (name.clone(), tmp_name.clone()))
                .collect()
        });
        for (name, tmp_name) in &copied {
            dest.message(&format!("rename file {tmp_name} to {name}"));
            dest.get_directory().rename(tmp_name, name)?;
        }
        self.core.copied_files.with(|copied| copied.clear());
        Ok(())
    }

    fn conflicts(&self, _other: &dyn CopyJob) -> bool {
        false
    }

    fn get_failed(&self) -> bool {
        self.core.exc.get().is_some()
    }

    /// A `TreeSet` in Java.
    fn get_file_names_to_copy(&self) -> Vec<String> {
        let names: BTreeSet<String> = self
            .core
            .to_copy
            .get()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        names.into_iter().collect()
    }

    fn get_file_names(&self) -> Vec<String> {
        self.files().keys().cloned().collect()
    }

    fn get_copy_state(&self) -> Option<Arc<CopyState>> {
        self.copy_state.clone()
    }

    fn get_total_bytes_copied(&self) -> i64 {
        self.core.tot_bytes_copied.get()
    }
}

/// A directory whose pending deletions the scenario sets.
struct PendingDeletionsDirectory {
    inner: FilterDirectory,
    pending: Mutex<HashSet<String>>,
}

impl PendingDeletionsDirectory {
    fn new(path: &Path) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            inner: FilterDirectory::new(Box::new(FSDirectory::open(path)?)),
            pending: Mutex::default(),
        }))
    }

    fn set_pending(&self, names: &[&str]) {
        *self.pending.lock().expect("pending") = names.iter().map(|n| n.to_string()).collect();
    }
}

impl Directory for PendingDeletionsDirectory {
    fn list_all(&self) -> Result<Vec<String>> {
        self.inner.list_all()
    }

    fn delete_file(&self, name: &str) -> Result<()> {
        self.inner.delete_file(name)
    }

    fn file_length(&self, name: &str) -> Result<i64> {
        self.inner.file_length(name)
    }

    fn create_output(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexOutput>> {
        self.inner.create_output(name, context)
    }

    fn create_temp_output(
        &self,
        prefix: &str,
        suffix: &str,
        context: &dyn IOContext,
    ) -> Result<Box<dyn IndexOutput>> {
        self.inner.create_temp_output(prefix, suffix, context)
    }

    fn sync(&self, names: &[&str]) -> Result<()> {
        self.inner.sync(names)
    }

    fn sync_metadata(&self) -> Result<()> {
        self.inner.sync_metadata()
    }

    fn rename(&self, source: &str, dest: &str) -> Result<()> {
        self.inner.rename(source, dest)
    }

    fn open_input(&self, name: &str, context: &dyn IOContext) -> Result<Box<dyn IndexInput>> {
        self.inner.open_input(name, context)
    }

    fn obtain_lock(&self, name: &str) -> Result<Box<dyn Lock>> {
        self.inner.obtain_lock(name)
    }

    fn close(&self) -> Result<()> {
        self.inner.close()
    }

    fn get_pending_deletions(&self) -> Result<HashSet<String>> {
        Ok(self.pending.lock().expect("pending").clone())
    }

    fn as_filter_directory(&self) -> Option<&dyn Directory> {
        self.inner.as_filter_directory()
    }

    fn directory_type_name(&self) -> &'static str {
        "PendingDeletionsDirectory"
    }

    /// `FilterDirectory.toString()` with this class's simple name.
    fn directory_to_string(&self) -> String {
        format!(
            "PendingDeletionsDirectory({})",
            self.inner.get_delegate().directory_to_string()
        )
    }

    fn ensure_open(&self) -> Result<()> {
        self.inner.ensure_open()
    }
}

// ---------------------------------------------------------------------------
// The scenarios without arguments
// ---------------------------------------------------------------------------

fn bytes_to_strings(r: &dyn Random, out: &Out) -> Result<()> {
    let mut values = vec![i64::MIN, -1025, -1, 0, 1, 512];
    for shift in (10..=60).step_by(10) {
        let threshold = 1i64 << shift;
        values.extend([threshold - 1, threshold, threshold + 1]);
        // x.25 and x.75: exact in binary, so %.1f meets a tie.
        for k in 1..=7 {
            values.push(k * threshold + threshold / 4);
            values.push(k * threshold + threshold / 4 * 3);
        }
    }
    values.push(i64::MAX);
    for _ in 0..200 {
        let bits = r.next_long();
        let shift = r.next_int_bound(64);
        values.push(((bits as u64) >> shift) as i64);
    }
    for value in values {
        out.println(format_args!("{value} -> {}", bytes_to_string(value)));
    }
    Ok(())
}

fn to_strings(r: &dyn Random, out: &Out) -> Result<()> {
    for _ in 0..20 {
        let version = r.next_long();
        let gen = r.next_long();
        let primary_gen = r.next_long();
        out.println(CopyState::new(
            Arc::new(JavaHashMap::new()),
            version,
            gen,
            Vec::new(),
            Arc::default(),
            primary_gen,
            None,
        ));
        let length = r.next_long();
        let checksum = r.next_long();
        out.println(FileMetaData::new(Vec::new(), Vec::new(), length, checksum));
    }
    Ok(())
}

/// One primary from an empty directory to its close, then a second one on the
/// same directory with `forcePrimaryVersion`.
fn primary(r: &dyn Random, out: &Out) -> Result<()> {
    let log = Log::new();
    let dir = scratch();
    log.root(&dir.path);
    let cfs = r.next_boolean();
    let id = r.next_int_bound(200);
    let primary_gen = i64::from(r.next_int_bound(5));
    let flush_and_refresh = |node: &OraclePrimary| -> Result<()> {
        out.println(format_args!(
            "flushAndRefresh {}",
            node.flush_and_refresh()?
        ));
        Ok(())
    };

    let writer = IndexWriter::new(open_dir(&dir.path)?, config(cfs, true)?)?;
    let node = OraclePrimary::new(writer, id, primary_gen, -1, log.stream())?;
    values(out, &log, &node, "init")?;

    flush_and_refresh(&node)?;
    values(out, &log, &node, "unchanged")?;

    let mut next = 5 + r.next_int_bound(5);
    add(node.writer(), r, 0, next)?;
    flush_and_refresh(&node)?;
    values(out, &log, &node, "added")?;

    let updated = r.next_int_bound(next);
    node.writer()
        .update_document(docid(updated), &doc(r, updated)?)?;
    let deleted = r.next_int_bound(next);
    node.writer()
        .delete_documents_by_terms(vec![docid(deleted)])?;
    flush_and_refresh(&node)?;
    values(out, &log, &node, "updated")?;

    // Before the first commit, the live commit data still holds the initial
    // version.
    node.commit()?;
    values(out, &log, &node, "committed")?;

    // A third segment starts a merge at the end of the flush, after its reader
    // was opened.
    let more = 1 + r.next_int_bound(5);
    add(node.writer(), r, next, more)?;
    next += more;
    flush_and_refresh(&node)?;
    values(out, &log, &node, "third segment")?;

    flush_and_refresh(&node)?;
    values(out, &log, &node, "merged")?;

    add(node.writer(), r, next, 1)?;
    next += 1;
    flush_and_refresh(&node)?;
    node.writer().force_merge(1)?;
    values(out, &log, &node, "before the forced merge is visible")?;
    flush_and_refresh(&node)?;
    values(out, &log, &node, "forced merge")?;

    node.commit()?;
    values(out, &log, &node, "committed again")?;
    list(out, &**node.get_directory())?;

    // An unreleased copy state makes close() wait until the timeout.
    let _unreleased = node.get_copy_state()?;
    node.set_remote_close_timeout_ms(50)?;
    node.close()?;
    probe(out, &log, &*node, "closed");

    let force = i64::from(100 + r.next_int_bound(1000));
    let writer = IndexWriter::new(open_dir(&dir.path)?, config(cfs, true)?)?;
    let node = OraclePrimary::new(writer, id + 1, primary_gen + 1, force, log.stream())?;
    values(
        out,
        &log,
        &node,
        &format!("reopened with forcePrimaryVersion={force}"),
    )?;

    add(node.writer(), r, next, 2)?;
    flush_and_refresh(&node)?;
    values(out, &log, &node, "added after reopening")?;
    node.commit()?;
    values(out, &log, &node, "committed after reopening")?;
    node.close()?;
    probe(out, &log, &*node, "closed after reopening");
    Ok(())
}

fn sync(
    out: &Out,
    log: &Log,
    primary: &OraclePrimary,
    node: &OracleReplica,
    step: &str,
) -> Result<()> {
    out.println(format_args!(
        "flushAndRefresh {}",
        primary.flush_and_refresh()?
    ));
    let job = node.new_nrt_point(primary.get_primary_gen(), primary.get_copy_state_version()?)?;
    out.println(format_args!(
        "newNRTPoint {} copying={}",
        or_null(job.map(|job| job.to_java_string())),
        node.is_copying()
    ));
    probe(out, log, node, &format!("{step}: syncing"));
    node.copy()?;
    synced(out, log, node, step)
}

fn synced(out: &Out, log: &Log, node: &OracleReplica, step: &str) -> Result<()> {
    probe(out, log, node, step);
    out.println(format_args!(
        "{} copying={}",
        searching(node)?,
        node.is_copying()
    ));
    list(out, &**node.get_directory())
}

/// One replica from an empty directory to its close, then a second one on the
/// same directory after a change of primary, which makes `start` copy the
/// index before it opens. The primary prints nothing.
fn replica(r: &dyn Random, out: &Out) -> Result<()> {
    let log = Log::new();
    let primary_dir = scratch();
    log.root(&primary_dir.path);
    let replica_dir = scratch();
    log.root(&replica_dir.path);
    let cfs = r.next_boolean();
    let id = r.next_int_bound(200);
    let open_primary = |id: i32, primary_gen: i64, force: i64| {
        OraclePrimary::new(
            IndexWriter::new(open_dir(&primary_dir.path)?, config(cfs, true)?)?,
            id,
            primary_gen,
            force,
            None,
        )
    };

    let primary = open_primary(0, 0, -1)?;
    let node = OracleReplica::new(id, open_dir(&replica_dir.path)?, &primary, log.stream())?;
    probe(out, &log, &*node, "constructed");
    node.begin(0)?;
    synced(out, &log, &node, "started")?;

    let mut next = 5 + r.next_int_bound(5);
    add(primary.writer(), r, 0, next)?;
    sync(out, &log, &primary, &node, "added")?;
    let version = primary.get_copy_state_version()?;

    let deleted = r.next_int_bound(next);
    primary
        .writer()
        .delete_documents_by_terms(vec![docid(deleted)])?;
    let more = 1 + r.next_int_bound(5);
    add(primary.writer(), r, next, more)?;
    next += more;
    sync(out, &log, &primary, &node, "deleted and added")?;

    node.commit()?;
    synced(out, &log, &node, "committed")?;

    primary.writer().force_merge(1)?;
    sync(out, &log, &primary, &node, "forced merge")?;

    let point = |version: i64| -> Result<String> {
        let job = node.new_nrt_point(0, version)?;
        Ok(or_null(job.map(|job| job.to_java_string())))
    };
    out.println(format_args!(
        "same version {}",
        point(primary.get_copy_state_version()?)?
    ));
    synced(out, &log, &node, "same version")?;
    out.println(format_args!("older version {}", point(version)?));
    synced(out, &log, &node, "older version")?;

    node.close()?;
    probe(out, &log, &*node, "closed");
    attempt(out, &log, "newNRTPoint after close", || new_point(&node));
    let dir = open_dir(&replica_dir.path)?;
    list(out, &*dir)?;
    infos(
        out,
        &SegmentInfos::read_latest_commit(Arc::clone(&dir))?,
        false,
    )?;
    dir.close()?;

    primary.commit()?;
    let force = primary.get_copy_state_version()? + 10;
    primary.close()?;
    let primary2 = open_primary(1, 1, force)?;
    add(primary2.writer(), r, next, 2)?;
    next += 2;
    out.println(format_args!(
        "flushAndRefresh {}",
        primary2.flush_and_refresh()?
    ));

    let node2 = OracleReplica::new(id, open_dir(&replica_dir.path)?, &primary2, log.stream())?;
    node2.begin(1)?;
    synced(out, &log, &node2, "restarted after a change of primary")?;

    // Files reported one by one are left out from here on.
    node2.set_verbose_files(false);
    add(primary2.writer(), r, next, 1)?;
    sync(out, &log, &primary2, &node2, "not verbose")?;
    node2.close()?;
    probe(out, &log, &*node2, "closed again");
    primary2.close()
}

fn new_point(node: &OracleReplica) -> Result<()> {
    node.new_nrt_point(0, i64::MAX).map(drop)
}

fn errors(r: &dyn Random, out: &Out) -> Result<()> {
    let log = Log::new();
    let id = r.next_int_bound(200);
    let docs = 1 + r.next_int_bound(5);

    // PrimaryNode
    let primary_dir = scratch();
    log.root(&primary_dir.path);
    let primary = OraclePrimary::new(
        IndexWriter::new(open_dir(&primary_dir.path)?, config(true, false)?)?,
        id,
        0,
        -1,
        None,
    )?;
    let print_timeout = || {
        out.println(format_args!(
            "remoteCloseTimeoutMs {}",
            primary.get_remote_close_timeout_ms()
        ));
    };
    print_timeout();
    for timeout in [-2, i32::MIN, 0, 1234, -1] {
        attempt(
            out,
            &log,
            &format!("setRemoteCloseTimeoutMs({timeout})"),
            || primary.set_remote_close_timeout_ms(timeout),
        );
        print_timeout();
    }
    add(primary.writer(), r, 0, docs)?;
    primary.flush_and_refresh()?;

    // ReplicaNode: a directory with pending deletions, refused before anything
    // is logged
    let replica_dir = scratch();
    log.root(&replica_dir.path);
    let dir = PendingDeletionsDirectory::new(&replica_dir.path)?;
    dir.set_pending(&["_0.cfs"]);
    attempt(out, &log, "pending deletions", || {
        OracleReplica::new(id, Arc::clone(&dir) as _, &primary, log.stream())?.close()
    });
    log.drain(out);

    // The write lock is taken: init fails, and closes a node that has no
    // searcher manager
    let other = open_dir(&replica_dir.path)?;
    let lock = other.obtain_lock(WRITE_LOCK_NAME)?;
    lock.ensure_valid()?;
    attempt(out, &log, "write lock held", || {
        OracleReplica::new(id, open_dir(&replica_dir.path)?, &primary, log.stream())?.close()
    });
    lock.close()?;
    other.close()?;
    log.drain(out);

    // start twice, the files being copied, and the calls after close
    dir.set_pending(&[]);
    let node = OracleReplica::new(id, dir, &primary, log.stream())?;
    node.begin(0)?;
    attempt(out, &log, "start twice", || node.begin(0));
    attempt(out, &log, "startCopyFile", || {
        node.start_copy_file("_0.cfs")
    });
    attempt(out, &log, "startCopyFile twice", || {
        node.start_copy_file("_0.cfs")
    });
    attempt(out, &log, "finishCopyFile", || {
        node.finish_copy_file("_0.cfs")
    });
    attempt(out, &log, "finishCopyFile twice", || {
        node.finish_copy_file("_0.cfs")
    });
    sync(out, &log, &primary, &node, "synced")?;
    node.commit()?;
    node.close()?;
    probe(out, &log, &*node, "closed");
    attempt(out, &log, "newNRTPoint after close", || new_point(&node));
    attempt(out, &log, "start after close", || node.begin(0));
    log.drain(out);

    // The commit point cannot be deleted at a start after a change of primary
    let dir2 = PendingDeletionsDirectory::new(&replica_dir.path)?;
    let node2 = OracleReplica::new(id, Arc::clone(&dir2) as _, &primary, log.stream())?;
    dir2.set_pending(&["segments_1"]);
    attempt(out, &log, "replica cannot start", || node2.begin(1));
    probe(out, &log, &*node2, "not started");

    primary.close()?;
    attempt(out, &log, "getCopyState after close", || {
        primary.get_copy_state().map(drop)
    });
    Ok(())
}

/// `newNRTPoint` launches and returns what `curNRTCopy` holds once its job has
/// started (`ReplicaNode.java:624-661`), not the job it built: here the job
/// puts another one in the field while it starts.
fn launched_job(r: &dyn Random, out: &Out) -> Result<()> {
    let log = Log::new();
    let primary_dir = scratch();
    log.root(&primary_dir.path);
    let primary = OraclePrimary::new(
        IndexWriter::new(open_dir(&primary_dir.path)?, config(true, false)?)?,
        0,
        0,
        -1,
        None,
    )?;
    let replica_dir = scratch();
    log.root(&replica_dir.path);
    let node = OracleReplica::new(1, open_dir(&replica_dir.path)?, &primary, log.stream())?;
    node.begin(0)?;
    probe(out, &log, &*node, "started");
    let docs = 1 + r.next_int_bound(5);
    add(primary.writer(), r, 0, docs)?;
    node.replace_starting.store(true, Ordering::SeqCst);
    sync(out, &log, &primary, &node, "replaced")?;
    node.close()?;
    primary.close()
}

// ---------------------------------------------------------------------------
// The scenarios on a shared directory
// ---------------------------------------------------------------------------

/// Two to four rounds, each of one to five new documents, then one update and
/// one deletion of drawn ids, then `flushAndRefresh`; without merges, so that
/// the commit keeps every file the copy state names.
fn write_infos(r: &dyn Random, path: &Path, out: &Out) -> Result<()> {
    let cfs = r.next_boolean();
    let primary_gen = i64::from(r.next_int_bound(5));
    let node = OraclePrimary::new(
        IndexWriter::new(open_dir(path)?, config(cfs, false)?)?,
        0,
        primary_gen,
        -1,
        None,
    )?;
    let rounds = 2 + r.next_int_bound(3);
    let mut next = 0;
    for _ in 0..rounds {
        let count = 1 + r.next_int_bound(5);
        add(node.writer(), r, next, count)?;
        next += count;
        let updated = r.next_int_bound(next);
        node.writer()
            .update_document(docid(updated), &doc(r, updated)?)?;
        let deleted = r.next_int_bound(next);
        node.writer()
            .delete_documents_by_terms(vec![docid(deleted)])?;
        node.flush_and_refresh()?;
    }
    let state = node.get_copy_state()?;
    node.release_copy_state(&state)?;
    node.commit()?;
    out.println(format_args!("gen {}", state.gen()));
    out.println(format_args!("version {}", state.version()));
    out.println(format_args!("bytes {}", hex(state.infos_bytes())));
    let decoded = decode(node.get_directory(), state.infos_bytes(), state.gen())?;
    infos(out, &decoded, true)?;
    node.close()
}

fn open_infos(r: &dyn Random, path: &Path, out: &Out) -> Result<()> {
    let primary_gen = i64::from(r.next_int_bound(5));
    let node = OraclePrimary::new(
        IndexWriter::new(open_dir(path)?, config(true, false)?)?,
        0,
        primary_gen,
        -1,
        None,
    )?;
    let state = node.get_copy_state()?;
    node.release_copy_state(&state)?;
    out.println(format_args!("gen {}", state.gen()));
    out.println(format_args!("version {}", state.version()));
    // Index header: magic (4), "segments" (1 + 8), version (4), id (16);
    // footer: checksum (8).
    let bytes = state.infos_bytes();
    out.println(format_args!(
        "bytes {}{}{}{}",
        hex(&bytes[..17]),
        ".".repeat(32),
        hex(&bytes[33..bytes.len() - 8]),
        ".".repeat(16)
    ));
    print_copy_state(out, &state)?;
    node.close()
}

/// The path of `dir`, as an argument of the Java program.
fn argument(dir: &Scratch) -> &str {
    dir.path.to_str().expect("a UTF-8 path")
}

/// The value of the line `<name> <value>` that `write-infos` prints.
fn field<'a>(dump: &'a str, name: &str) -> &'a str {
    dump.lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
        .unwrap_or_else(|| panic!("no line {name:?} in:\n{dump}"))
}

/// `write-infos` by Rucene in a new directory, and what it prints.
fn written_by_rust(seed: i64) -> (Scratch, String) {
    let dir = scratch();
    let path = dir.path.clone();
    let dump = rust_side(seed, move |r, out| write_infos(r, &path, out));
    (dir, dump)
}

/// `write-infos` by Lucene in a new directory, and what it prints.
fn written_by_java(seed: i64) -> (Scratch, String) {
    let dir = scratch();
    let dump = sprint17_oracle::run(Module::Replicator, "write-infos", seed, &[argument(&dir)]);
    (dir, dump)
}

// ---------------------------------------------------------------------------
// The tests
// ---------------------------------------------------------------------------

/// Runs `scenario` in both engines and compares what they print.
fn compare(name: &str, seed: i64, scenario: fn(&dyn Random, &Out) -> Result<()>) {
    let java = sprint17_oracle::run(Module::Replicator, name, seed, &[]);
    sprint17_oracle::assert_same(&java, &rust_side(seed, scenario));
}

#[test]
fn bytes_to_string_equals_lucene() {
    compare("bytes-to-string", SEED, bytes_to_strings);
}

#[test]
fn to_string_equals_lucene() {
    compare("to-string", SEED, to_strings);
}

#[test]
fn primary_equals_lucene() {
    for seed in CFS_SEEDS {
        compare("primary", seed, primary);
    }
}

#[test]
fn replica_equals_lucene() {
    for seed in CFS_SEEDS {
        compare("replica", seed, replica);
    }
}

#[test]
fn errors_equal_lucene() {
    compare("errors", SEED, errors);
}

#[test]
fn the_launched_job_equals_lucene() {
    compare("launched-job", SEED, launched_job);
}

/// Rucene reads the `infosBytes` Lucene wrote as Lucene reads them.
#[test]
fn write_infos_of_lucene_decode_the_same() {
    for seed in CFS_SEEDS {
        let (dir, java) = written_by_java(seed);
        let gen: i64 = field(&java, "gen").parse().expect("a generation");
        let bytes = parse_hex(field(&java, "bytes"));
        let path = dir.path.clone();
        let rust = rust_side(seed, move |_, out| {
            let dir = open_dir(&path)?;
            let decoded = decode(&dir, &bytes, gen)?;
            out.println(format_args!("gen {}", decoded.generation()));
            out.println(format_args!("version {}", decoded.version()));
            out.println(format_args!("bytes {}", hex(&bytes)));
            infos(out, &decoded, true)?;
            dir.close()
        });
        sprint17_oracle::assert_same(&java, &rust);
    }
}

/// Lucene reads the `infosBytes` Rucene wrote as Rucene reads them.
#[test]
fn read_infos_of_rucene_decode_the_same() {
    for seed in CFS_SEEDS {
        let (dir, rust) = written_by_rust(seed);
        let java = sprint17_oracle::run_with_input(
            Module::Replicator,
            "read-infos",
            seed,
            &[argument(&dir), field(&rust, "gen")],
            field(&rust, "bytes"),
        );
        let decoded = rust.find("infos version=").expect("the decoded infos");
        sprint17_oracle::assert_same(&java, &rust[decoded..]);
    }
}

/// Both engines, on one index, publish the same copy state and, but for the
/// random header id and the checksum over it, the same `infosBytes`.
#[test]
fn open_infos_equal_lucene() {
    for seed in CFS_SEEDS {
        for (dir, _) in [written_by_java(seed), written_by_rust(seed)] {
            let java =
                sprint17_oracle::run(Module::Replicator, "open-infos", seed, &[argument(&dir)]);
            let path = dir.path.clone();
            let rust = rust_side(seed, move |r, out| open_infos(r, &path, out));
            sprint17_oracle::assert_same(&java, &rust);
        }
    }
}

// ---------------------------------------------------------------------------
// The scenarios on a plain node
// ---------------------------------------------------------------------------

/// A node that is neither primary nor replica: only what `Node` itself does.
struct OracleNode {
    core: NodeCore,
}

impl OracleNode {
    fn new(id: i32, dir: Arc<dyn Directory>, stream: Option<Arc<dyn PrintStream>>) -> Self {
        Self {
            core: NodeCore::new(id, dir, None, stream, false),
        }
    }

    /// A node whose directory, `null` in Java, no scenario reads.
    fn without_dir(id: i32, stream: Option<Arc<dyn PrintStream>>) -> Self {
        Self::new(id, Arc::new(ByteBuffersDirectory::new()), stream)
    }
}

impl Node for OracleNode {
    fn node_core(&self) -> &NodeCore {
        &self.core
    }

    fn commit(&self) -> Result<()> {
        Ok(())
    }

    fn is_closed(&self) -> bool {
        false
    }

    fn close(&self) -> Result<()> {
        Ok(())
    }
}

/// `ReplicatorOracle.nodeMessage`.
fn node_messages(r: &dyn Random, out: &Out) -> Result<()> {
    let log = Log::new();
    let threads = ["oracle", "t", "exactly-11c", "a-name-longer-than-eleven"];
    let ids = [0, 7, 42, 100, 12345];
    node_message(None, "not printed");
    node_message_with_id(None, 1, "not printed");
    OracleNode::without_dir(1, None).message("not printed");
    for thread in threads {
        set_current_thread_name(thread);
        let words = 1 + r.next_int_bound(6);
        let text = corpus::text(r, words as usize);
        for message in [
            text.clone(),
            String::new(),
            format!("100% %d %s {text}"),
            format!("{text}\n  second"),
        ] {
            node_message(Some(&*log.stream), &message);
            for id in ids {
                node_message_with_id(Some(&*log.stream), id, &message);
                OracleNode::without_dir(id, log.stream()).message(&message);
            }
        }
    }
    set_current_thread_name("oracle");
    log.drain(out);
    for id in ids {
        let node = OracleNode::without_dir(id, log.stream());
        out.println(format_args!(
            "{} {} verbose={}",
            node.to_java_string(),
            node.name(),
            node.is_verbose_files()
        ));
    }
    Ok(())
}

fn read_metadata(out: &Out, log: &Log, node: &OracleNode, name: &str) {
    attempt(out, log, &format!("read {name}"), || {
        match node.read_local_file_meta_data(name)? {
            None => out.println("null"),
            Some(meta_data) => out.println(format_args!(
                "{meta_data} length={} checksum={} header={} footer={}",
                meta_data.length(),
                meta_data.checksum(),
                hex(meta_data.header()),
                hex(meta_data.footer())
            )),
        }
        Ok(())
    });
    log.drain(out);
}

/// Every file of `path` but `write.lock`, in name order; then a missing file;
/// then copies of one drawn file, altered as their names tell; then a missing
/// and two altered files with `set_verbose_files(false)`, which logs nothing.
fn metadata(r: &dyn Random, path: &Path, out: &Out) -> Result<()> {
    let log = Log::new();
    log.root(path);
    let mut names = Vec::new();
    {
        let dir = open_dir(path)?;
        let node = OracleNode::new(1, Arc::clone(&dir), log.stream());
        for name in dir.list_all()? {
            if name != WRITE_LOCK_NAME {
                read_metadata(out, &log, &node, &name);
                names.push(name);
            }
        }
        read_metadata(out, &log, &node, "missing");
        dir.close()?;
    }

    let chosen = &names[r.next_int_bound(names.len() as i32) as usize];
    let original = std::fs::read(path.join(chosen))?;
    out.println(format_args!("chosen {chosen}"));
    let length = original.len();
    let header = 1 + r.next_int_bound(16) as usize;
    // The id follows the magic (4), the codec name (1 + its length) and the
    // version (4).
    let id = 4 + 1 + usize::from(original[4]) + 4 + r.next_int_bound(16) as usize;
    let bit = r.next_int_bound(8);
    let flip = |at: usize| {
        let mut copy = original.clone();
        copy[at] ^= 1 << bit;
        copy
    };
    let extended = [&original[..], &[0]].concat();
    let altered: BTreeMap<&str, Vec<u8>> = BTreeMap::from([
        ("cut_to_0", Vec::new()),
        ("cut_in_header", original[..header].to_vec()),
        ("cut_by_1", original[..length - 1].to_vec()),
        ("cut_by_footer", original[..length - 16].to_vec()),
        ("extended_by_1", extended),
        ("flip_header_magic", flip(0)),
        ("flip_id", flip(id)),
        ("flip_footer_magic", flip(length - 16)),
        ("flip_algorithm", flip(length - 9)),
        ("flip_checksum_high", flip(length - 8)),
        ("flip_checksum_low", flip(length - 1)),
    ]);

    let copies = scratch();
    log.root(&copies.path);
    for (name, bytes) in &altered {
        std::fs::write(copies.path.join(name), bytes)?;
    }
    let dir = open_dir(&copies.path)?;
    let node = OracleNode::new(1, Arc::clone(&dir), log.stream());
    for name in altered.keys() {
        read_metadata(out, &log, &node, name);
    }
    node.set_verbose_files(false);
    for name in ["missing", "cut_to_0", "flip_id"] {
        read_metadata(out, &log, &node, name);
    }
    dir.close()
}

#[test]
fn node_message_equals_lucene() {
    compare("node-message", SEED, node_messages);
}

/// Both engines read the same metadata from the files either of them wrote.
#[test]
fn metadata_equal_lucene() {
    for seed in CFS_SEEDS {
        for (dir, _) in [written_by_java(seed), written_by_rust(seed)] {
            let java =
                sprint17_oracle::run(Module::Replicator, "metadata", seed, &[argument(&dir)]);
            let path = dir.path.clone();
            let rust = rust_side(seed, move |r, out| metadata(r, &path, out));
            sprint17_oracle::assert_same(&java, &rust);
        }
    }
}
