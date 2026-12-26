# Module Specification: `replicator`

**Spec ID:** REPLICATOR  
**Java module:** `lucene/replicator` (package `org.apache.lucene.replicator.nrt`)  
**Crate:** `crates/rucene-replicator`

## 1. Purpose

Provide near-real-time index replication, as Lucene 10.6.1 `lucene/replicator` does: after each refresh of the primary node, the replicas copy its new index files and search the same point in time without indexing. The module holds the algorithm only. It has no transport, as Lucene's has none: how the nodes exchange messages and files belongs to the application.

## 2. Key classes / concepts ported

- `Node` — base class of the two nodes: directory, searcher manager, messages, metadata of the local files.
- `PrimaryNode` — owns the `IndexWriter`, publishes each NRT point as a `CopyState`, waits for the copies in progress when it closes.
- `ReplicaNode` — syncs on start, copies each new NRT point, pre-copies merged segments, commits.
- `CopyJob` (with `CopyJob.OnceDone`) — one set of files to copy; takes over the files a previous job already copied.
- `CopyOneFile` — one file: copies in chunks to a temporary file and verifies the checksum.
- `CopyState` — the files, version, generations and serialized `SegmentInfos` of one NRT point.
- `FileMetaData` — header, footer, length and checksum that identify a file.
- `NodeCommunicationException` — a non-fatal failure of the transport.
- `ReplicaFileDeleter` (package-private in Java) — reference counts of the files of a replica.
- `SegmentInfosSearcherManager` (package-private in Java) — searcher manager over a received `SegmentInfos`.
- `PreCopyMergedSegmentWarmer` (package-private in Java) — copies a merged segment to the replicas before the primary publishes it.

## 3. What an application implements

| Type | Methods without a default | Purpose |
|---|---|---|
| `PrimaryNode` | `pre_copy_merged_segment_files` | Copy a merged segment to the replicas before the primary searches it. |
| `ReplicaNode` | `new_copy_job` | Build the `CopyJob` that fetches files from the primary. |
| `ReplicaNode` | `launch` | Run a `CopyJob` in the background. |
| `ReplicaNode` | `send_new_replica` | Tell the primary that a replica started. |
| `CopyJob` | `new_copy_one_file`, `start`, `run_blocking`, `conflicts`, `finish`, `get_failed`, `get_file_names_to_copy`, `get_file_names`, `get_copy_state`, `get_total_bytes_copied`, `compare_to`, `to_java_string` | Copy one set of files over the transport. |

- Each type also returns its core struct (`primary_core`, `replica_core`, `node_core`, `copy_job_core`); a `CopyJob` also returns itself as `Any` (`as_any`), for the cast Java makes on the other job.
- `Node::commit`, `is_closed` and `close` have no default. The implementation calls the functions of the same name in `nrt::primary_node` or `nrt::replica_node`.
- The transport of the primary calls `get_copy_state` before it sends the files of an NRT point and `release_copy_state` after it. The transport of the replica calls `start` once, then `new_nrt_point` for each new point.
- The nodes of `crates/rucene-replicator/tests/nrt/`, ported from Lucene's tests, are a complete example over TCP. They are test code, as in Lucene.

## 4. Design notes

- One Rust module per Java source file, under `rucene_replicator::nrt`. `nrt::monitor` and `jdk` have no Java source file: they port the parts of the JDK the module relies on.
- **Abstract class = trait + core struct.** The Java fields live in `NodeCore`, `PrimaryNodeCore`, `ReplicaNodeCore` and `CopyJobCore`. The traits `Node`, `PrimaryNode: Node`, `ReplicaNode: Node` and `CopyJob` declare the abstract methods as required and the concrete ones as provided. The body of a concrete method that is overridden or called through `super` is a public function of its module (`replica_node::close`).
- **Two-phase construction.** The Java constructors hand out `this`. A subclass builds its core and its `Arc`, then calls the module's `init`, which runs the body of the Java constructor.
- **Monitor.** `nrt::monitor::Monitor` is Java's reentrant monitor: `synchronized`, interruptible `wait` and `wait(long)`, `notify`, `notifyAll`, `holdsLock`. A panic releases it without poisoning it. It stays in this crate; `IndexWriter` keeps its own lock. The lock order of the replica side is in the documentation of `nrt::replica_node`.
- **Package-private members the tests read are `pub`**, with a documentation line that says so.
- **Object identity** (`curNRTCopy == job`, `curInfos == copyState.infos()`, the identity set of merge jobs) is `Arc::ptr_eq`.
- **Reference cycles** that Java's garbage collector frees use `Weak`: warmer to primary, `OnceDone` callback to replica, searcher manager and file deleter to node, `CopyJob.dest` and `CopyOneFile.dest` to replica. Once a node is dropped, a job, a copy or a warmer that still needs it raises `AlreadyClosedException`.
- **Visible `HashMap` order** (files on the wire, copy order, messages) is that of Java: `JavaHashMap` and `JavaHashSet` of the core, and `jdk::ConcurrentHashMap`.
- **`ReferenceManager<ManagedSearcher>`** of the core stands for `ReferenceManager<IndexSearcher>`.
- **The clock** is `rucene::util::nano_time`, the port of `System.nanoTime()`. Processes of one host can compare its values on Unix.
- **Shared infos.** `PrimaryNode.curInfos`, `CopyState.infos` and the reader opened on them are one Java object. `rucene::index::SharedSegmentInfos` is that object: its clones are handles on the same `SegmentInfos`. `SharedSegmentInfos::commit` holds no lock while it writes and syncs the file.
- **Reopening.** `SegmentInfosSearcherManager` passes the leaves of the current reader to `StandardDirectoryReader::open_with_segment_infos`, which shares the reader of every unchanged segment and casts each leaf to `SegmentReader`, as Java does.
- **Missing metadata.** `readLocalFileMetaData` returns Java's `null` for a file that is absent or corrupt; here it returns `None`, and the maps of files to copy hold `Option` values where Java's hold `null`.
- **File deletion.** `ReplicaFileDeleter` uses the core's `util::file_deleter::FileDeleter`, which holds no lock while it calls the directory or the messenger.

## 5. Declared divergences

In the module:

| Item | Lucene | Rucene |
|---|---|---|
| Construction (`nrt`) | The superclass constructor runs before the fields of the subclass are assigned; an overridden `message`, `close` or `cancel` that it calls finds `null`. | The fields are assigned before `init` runs. |
| Node references (`nrt`) | An object keeps its node alive. | The reference is weak. Once every `Arc` of the node is dropped, a job, copy or warmer that still runs gets `AlreadyClosedException`. |
| `NodeCore::mgr` | `ReferenceManager<IndexSearcher>`. | `ReferenceManager<ManagedSearcher>`. |
| `SegmentInfosSearcherManager` | Extends `ReferenceManager`. | Holds one. |
| `ReplicaNode::new_nrt_point` | Calls `launch(curNRTCopy)`; when that field became `null`, the `NullPointerException` comes from inside `launch`. | The `NullPointerException` comes before `launch` is called. |
| `jdk::class_name_in` | `ClassCastException` names the class of the object. | The name comes from the object's `toString()`; when that text does not show the class, the text takes its place. |
| `jdk`: name of a thread without a name | `Thread-<n>`. | The thread's `ThreadId`. |

In the core items the module uses:

| Item | Lucene | Rucene |
|---|---|---|
| `StandardDirectoryReader::open_with_segment_infos` | `ClassCastException` names the class of the reader. | Same limit as `jdk::class_name_in`. |
| `util::nano_time` | One clock for the host. | The same on Unix. On other targets the value counts from the first call in the process, so values of two processes cannot be compared. |
| `util::print_stream::print_stack_trace` | Prints one `\tat` line per stack frame. | Prints the error and its causes only. |
| `util::concurrent::wait_interruptibly`, under `Monitor` waits | An interrupt or a notification ends the wait at once. | The thread waits in stretches of at most 10 ms: an interrupt can arrive that much later, an unbounded wait can return without a notification, and a bounded wait can miss one until its deadline. |

The test support in `crates/rucene-replicator/tests/nrt/` declares its own divergences, all in what replaces the JVM and its sockets, threads and processes (`java_lang`, `java_net`, `java_process`) and in the lifetime of connections and jobs (`connection`, `simple_copy_job`, `jobs`).

## 6. Tests

In `crates/rucene-replicator/`:

- **Lucene's suites** (`tests/replicator_tests.rs`): `TestNRTReplication` (13 methods), `TestStressNRTReplication` (1) and `TestSimpleServer` (1, the node each of the others starts as a child process). Every method of the first two is `@Nightly` and runs with `tests.nightly=true` only.
- **Across engines** (`cross_engine_replication`, 12 methods): six scenarios, each with a Lucene primary and a Rucene replica and the reverse. The Lucene node is the unchanged `TestSimpleServer` of `tests/fixtures/replicator-java/`. After each flush all nodes search the same version and find the same documents, and the index files that both hold are equal byte by byte. At the end, `CheckIndex` of both engines accepts each directory.
- **Across machines** (`multi_host_replication`, 7 methods): `RUCENE_REPLICATOR_HOSTS` names the hosts; without it every node runs on the local host. The documentation of `tests/nrt/multi_host.rs` states what a host needs.
- **Oracle** (`tests/replicator_oracle.rs`, 10 tests): the values, messages and exceptions of the module equal those of Lucene 10.6.1 from the same seed. The random segment id of `infosBytes` and the checksum that covers it are masked, because each write draws a new id.
- **Unit tests** in `src/nrt/` (12): `Monitor` against a Java monitor, exception classes and causes, calls back into the file deleter, and the equality of the ported records.

Results on 2026-12-25:

| Run | Result |
|---|---|
| `TestNRTReplication`, `tests.nightly=true`, three seeds | 13 of 13 methods pass with each |
| `TestStressNRTReplication`, `tests.nightly=true`, three seeds | passes with each |
| Across engines | 12 of 12 methods pass |
| Across machines, nodes on three hosts, and all on one host | 7 of 7 methods pass in both |
| Oracle | 10 of 10 tests pass |
| Unit tests | 12 of 12 pass |

## 7. Acceptance criteria

- `rucene` is the only dependency, as `:lucene:core` is of Lucene's module.
- Every member of the 11 Java source files has its counterpart, with Java's messages, exception classes and lock order.
- Every divergence is declared where it occurs, in a **Divergence from Lucene** paragraph.
- `python3 tools/census/sprint17_tests.py --lucene /tmp/lucene1061/lucene replicator` reports the 3 test classes and 15 methods of Lucene as ported.
- The tests of section 6 pass.
