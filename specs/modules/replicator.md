# Module Specification: `replicator`

**Spec ID:** REPLICATOR  
**Java module:** `lucene/replicator` (package `org.apache.lucene.replicator.nrt`)  
**Crate:** `crates/rucene-replicator`  
**State:** in progress

## 1. Purpose

Provide near-real-time index replication, as Lucene 10.6.1 `lucene/replicator` does: after each refresh of the primary node, the replicas copy its new index files and search the same point in time without indexing. The module holds the algorithm only; the transport between nodes belongs to the subclasses.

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

## 3. Design notes

- One Rust module per Java source file, under `rucene_replicator::nrt`. `nrt::monitor` and `jdk` have no Java source file: they port the parts of the JDK the module relies on.
- **Abstract class = trait + core struct.** The Java fields live in `NodeCore`, `PrimaryNodeCore`, `ReplicaNodeCore` and `CopyJobCore`. The traits `Node`, `PrimaryNode: Node`, `ReplicaNode: Node` and `CopyJob` declare the abstract methods as required and the concrete ones as provided. The body of a concrete method that is overridden or called through `super` is a public function of its module (`replica_node::close`).
- **Two-phase construction.** The Java constructors hand out `this`. A subclass builds its core and its `Arc`, then calls the module's `init`, which runs the body of the Java constructor.
- **Monitor.** `nrt::monitor::Monitor` is Java's reentrant monitor: `synchronized`, interruptible `wait` and `wait(long)`, `notify`, `notifyAll`, `holdsLock`. A panic releases it without poisoning it. It stays in this crate; `IndexWriter` keeps its own lock. The lock order of the replica side is in the documentation of `nrt::replica_node`.
- **Package-private members the tests read are `pub`**, with a documentation line that says so.
- **Object identity** (`curNRTCopy == job`, `curInfos == copyState.infos()`, the identity set of merge jobs) is `Arc::ptr_eq`.
- **Reference cycles** that Java's garbage collector frees use `Weak`: warmer to primary, `OnceDone` callback to replica, searcher manager and file deleter to node, `CopyJob.dest` and `CopyOneFile.dest` to replica. Once a node is dropped, an object that still needs it raises `AlreadyClosedException`.
- **Visible `HashMap` order** (files on the wire, copy order, messages) is that of Java: `JavaHashMap` and `JavaHashSet` of the core, and `jdk::ConcurrentHashMap`.
- **`ReferenceManager<ManagedSearcher>`** of the core stands for `ReferenceManager<IndexSearcher>`.
- **The clock** is `rucene::util::nano_time`, which processes of one host can compare.

## 4. Acceptance criteria

- `rucene` is the only dependency, as `:lucene:core` is of Lucene's module.
- Every member of the 11 Java source files has its counterpart, with Java's messages, exception classes and lock order.
- Every divergence is declared where it occurs, in a **Divergence from Lucene 10.6.1** paragraph.
