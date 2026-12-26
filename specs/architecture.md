# Rucene — Architecture Specification

**Spec ID:** ARCH  
**Scope:** Rust crate structure, public API design, threading model, core abstractions, and error handling.

## 1. Crate structure

Lucene Core is **one Cargo crate** (`rucene`), the root of a workspace. The other Lucene modules and the third-party libraries they need are separate crates in `crates/`, listed in [`README.md`](../README.md). Modules inside `src/` mirror Lucene Core's Java package names:

| Java package | Rust module | Cargo feature |
|--------------|-------------|---------------|
| `org.apache.lucene.util` | `rucene::util` | `util` |
| `org.apache.lucene.store` | `rucene::store` | `store` |
| `org.apache.lucene.document` | `rucene::document` | `document` |
| `org.apache.lucene.analysis` | `rucene::analysis` | `analysis` |
| `org.apache.lucene.codecs` | `rucene::codecs` | `codecs` |
| `org.apache.lucene.index` | `rucene::index` | `index` |
| `org.apache.lucene.search` | `rucene::search` | `search` |

Every module is always compiled: the per-module features are declared in `Cargo.toml` but gate no code. The default features are `std` and `mmap`.

## 2. Public API design

- **Names:** Prefer Java Lucene class and method names converted to Rust naming conventions (`PascalCase` types, `snake_case` methods). Where a direct conversion would clash with a Rust keyword or reserved name, append an underscore suffix or use a closely related name, and document the mapping.
- **Organization:** Keep the same package/module hierarchy to make side-by-side comparison easy.
- **Idioms:** Use Rust `Result`, `Option`, iterators, and builders where they improve ergonomics without obscuring the Lucene equivalent.

## 3. Threading model

- The **public API is synchronous**, as Lucene's is: calls block the calling thread, and those that can fail return `Result`. The crate has no async runtime.
- `IndexSearcher` searches on the calling thread. When the caller provides an `Executor` (`IndexSearcher::with_executor`), `TaskExecutor` runs the slices on that executor and on the calling thread.
- `Directory` I/O is synchronous.
- Backpressure is Lucene's: `DocumentsWriterStallControl` stalls indexing threads while flushes fall behind, and `ConcurrentMergeScheduler` stalls them while merges do.
- A running merge stops when it is aborted (`OneMerge::check_aborted`), and a search stops, with partial results, once the `QueryTimeout` set on its searcher (`IndexSearcher::set_timeout`) expires.

## 4. Core abstractions

Core Lucene abstractions are modeled as **generic traits with associated types** whenever possible:

- `Directory`
- `IndexInput`
- `IndexOutput`
- `Analyzer`
- `Codec`

`dyn` trait objects are reserved for extension points where runtime polymorphism is required (e.g., user-provided codecs or analyzers registered in a plugin registry).

## 5. Error handling

All recoverable errors are returned as `Result<T, LuceneError>`. `LuceneError::kind` gives the `LuceneErrorKind`, among them:

- `LuceneErrorKind::Io` wraps `std::io::Error`.
- `LuceneErrorKind::CorruptIndex` maps Java `CorruptIndexException`.
- `LuceneErrorKind::IndexFormatNotSupported` maps unsupported format exceptions.
- `LuceneErrorKind::IllegalArgument` / `LuceneErrorKind::IllegalState` map the Java equivalents.
- `LuceneErrorKind::ResourceLimit` captures security/resource-boundary violations.
- `LuceneErrorKind::Cancelled` stands for a cancelled operation; no library code returns it.

`panic!` is not used for error reporting in library code.

## 6. Concurrency model

- `IndexWriter` allows multiple concurrent document operations coordinated internally, matching Java Lucene semantics.
- Shared state is protected by the locks, condition variables, and atomics of `std::sync`, where Lucene uses monitors, locks, and `volatile` fields.
- The multi-reader/single-writer invariant is enforced by `IndexWriter` and `Directory` together.
- `ConcurrentMergeScheduler` runs segment merges on background OS threads.
- Lucene's per-thread buffers and contexts are modeled with OS thread-local storage.

## 7. Memory management

- Buffer and transient object reuse is implemented via fixed-size object pools.
- Hard memory ceilings are configurable per query and per server.
- Memory-mapped I/O is provided through `memmap2` only for indexes explicitly marked as trusted.

## 8. Unsafe policy

- `#![deny(unsafe_code)]` is enabled at the crate root.
- Any future use of `unsafe` requires a written justification, a security review, and explicit removal of the deny directive for the affected module.
