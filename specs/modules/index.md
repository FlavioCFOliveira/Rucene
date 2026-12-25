# Module Specification: `index`

**Spec ID:** INDEX  
**Java package:** `org.apache.lucene.index`  
**Cargo feature:** `index`

## 1. Purpose

Implement the indexing engine: document ingestion, segment creation, merging, commits, and near-real-time readers.

## 2. Key classes / concepts to port

- `IndexWriter` — main indexing entry point.
- `IndexWriterConfig` — configuration builder.
- `IndexReader` / `DirectoryReader` / `SegmentReader`.
- `IndexCommit` / `IndexDeletionPolicy`.
- `SegmentInfos` / `SegmentInfo` / `SegmentCommitInfo`.
- `MergePolicy` / `MergeScheduler` / `MergeTrigger`.
- `CodecReader` / `StoredFieldsReader` / `NormsProducer` / `DocValuesProducer`.
- `LiveDocs` / `Bits` for deleted documents.

## 3. Design notes

- Public API is synchronous; `IndexWriter` and `IndexReader` are thread-safe, and multiple concurrent document operations are coordinated internally like Java Lucene.
- `ConcurrentMergeScheduler` runs merges on background OS threads; aborted merges stop.
- Durability semantics (fsync, two-phase commit) match Java Lucene byte-for-byte.
- `segments_N` is written in version 11 and read in versions 9 to 11; see [`compatibility.md`, section 2.1](../compatibility.md#21-formats-changed-between-lucene-1050-and-1061).
- `IndexWriterConfig::set_max_doc_values_overlays(n)` enables incremental doc-values updates: an update that only sets values is written as a sparse overlay, and at most `n` overlays per field accumulate before they are folded into one. The default, 0, rewrites the whole column.
- Graceful shutdown flushes pending documents and finishes active merges.

## 4. Acceptance criteria

- `IndexWriter` can create an index, add documents, commit, and close.
- Committed indexes are readable by Java Lucene 10.6.1.
- NRT reader returns a reader that sees recent uncommitted changes.
- Merge policies produce the same segment layout as Java Lucene for deterministic inputs.
