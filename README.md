# Rucene

[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![MSRV: 1.100](https://img.shields.io/badge/rustc-1.100%2B-orange.svg)](Cargo.toml)
[![Release: v0.4.0](https://img.shields.io/badge/release-v0.4.0-green.svg)](https://github.com/FlavioCFOliveira/Rucene/releases/tag/v0.4.0)

Rucene is a Rust port of **Apache Lucene Core 10.6.1**, the full-text search
library. It reproduces Lucene's modules, behaviour and contracts in Rust, and
reads and writes index files in Lucene 10.6.1's formats. It also reads the
indexes Lucene 10.5.0 writes (see [Index compatibility](#index-compatibility)).

Release 0.4.0 is the first that ports Lucene 10.6.1; release 0.3.0 ports Lucene
10.5.0. The differences are in [`CHANGELOG.md`](CHANGELOG.md#040---2026-12-26).

## Goals

The project aims at parity with Apache Lucene Core 10.6.1 along two dimensions:

1. **Functional parity**: the same functionality and the same modular
   organization, in a different language.
2. **Index compatibility**: reading and writing index files that are
   compatible with Apache Lucene Core 10.6.1.

Where the port cannot reproduce Lucene exactly, the divergence is declared in
the documentation of the item concerned.

## Status

* **Version 0.4.0** is the last release. The public API still changes between
  minor releases: 0.2.0, 0.3.0 and 0.4.0 all contain breaking changes,
  listed with their migration in [`CHANGELOG.md`](CHANGELOG.md).
* **Lucene 10.6.1** is the reference version (see
  [What changes with Lucene 10.6.1](#what-changes-with-lucene-1061)).
* **Not on crates.io.** The crate name `rucene` is taken there by another
  project; use the Git repository (see [Installation](#installation)).
* **Verified against Lucene by tests**: portability tests and Java-oracle
  tests run Lucene 10.6.1 and compare its results and index files with
  Rucene's (see [Building and testing](#building-and-testing)). Index
  compatibility is certified in both directions (see
  [Index compatibility](#index-compatibility)).
* **Known limitations** of each release are listed in
  [`CHANGELOG.md`](CHANGELOG.md) and in the [release notes](docs/releases/).

## Installation

Add the crate as a Git dependency, pinned to a release tag:

```toml
[dependencies]
rucene = { git = "https://github.com/FlavioCFOliveira/Rucene", tag = "v0.4.0" }
```

This tag ports Lucene 10.6.1. The tags up to `v0.3.0` port Lucene 10.5.0.

Rucene requires Rust 1.100 or later. The default features are `std` and
`mmap` (see [Features](#features)).

## Quick start

Index two documents in a directory on disk, then search them with a term
query:

```rust
use std::sync::Arc;

use rucene::document::{Document, Store, TextField};
use rucene::index::directory_reader;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::{IndexReader, Term};
use rucene::search::{IndexSearcher, TermQuery};
use rucene::store::{Directory, FSDirectory};
use rucene::util::BytesRef;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Open (or create) an index directory on disk.
    std::fs::create_dir_all("example-index")?;
    let directory: Arc<dyn Directory> =
        Arc::new(FSDirectory::open(std::path::Path::new("example-index"))?);

    // Index two documents. `IndexWriterConfig::new()` uses StandardAnalyzer,
    // as Lucene's no-argument constructor does.
    let writer = IndexWriter::new(Arc::clone(&directory), IndexWriterConfig::new())?;
    for text in ["Rucene is a Rust port of Apache Lucene", "Lucene is a search library"] {
        let mut doc = Document::new();
        doc.add(TextField::new("body", text.to_owned(), Store::YES)?);
        writer.add_document(&doc)?;
    }
    writer.commit()?;
    writer.close()?;

    // Search: StandardAnalyzer lower-cases terms, so query the term "rust".
    let reader = directory_reader::open(directory)?;
    let searcher = IndexSearcher::new(reader as Arc<dyn IndexReader>)?;
    let query = Arc::new(TermQuery::new(Term::new("body", BytesRef::new(b"rust".to_vec()))));
    let top = searcher.search(query, 10)?;
    println!("total hits: {}", top.total_hits.value());

    let stored = searcher.stored_fields()?;
    for hit in &top.score_docs {
        let doc = stored.document(hit.doc)?;
        println!("{:.3}  {}", hit.score, doc.get("body").unwrap_or_default());
    }
    Ok(())
}
```

The API follows Lucene's names and module layout (`IndexWriter`,
`IndexSearcher`, `TermQuery`, …), so Lucene's documentation applies. The
index this example writes uses the `Lucene104` codec. Two complete command-line examples
are in the workspace: `crates/rucene-cli-example` and `crates/rucene-cli-base`.

## What changes with Lucene 10.6.1

Release 0.4.0 moves from Lucene 10.5.0 to 10.6.1. The changes a user of the
crates sees first are:

* **Index format.** `segments_N` is written in version 11 and doc values in
  version 3, with a new file, `.dvp`. Indexes of Lucene 10.5.0 are read; Lucene
  10.5.0 and Rucene 0.3.0 cannot open an index that Rucene now commits to.
* **Incremental doc-values updates**, off by default:
  `IndexWriterConfig::set_max_doc_values_overlays`. Sorted-numeric doc values can
  be updated in place: `IndexWriter::update_sorted_numeric_doc_value`.
* **Vector similarity queries** have two explicit kinds, `Adaptive` and the
  deprecated `Explicit`; the ambiguous constructors are gone.
* **Thai analysis** produces different terms, so an existing Thai index may need
  to be reindexed.
* **New components:** `StableTflSimilarity`, `CachingCollectorManager`,
  `CaseFoldingFilter`, the Thai filters, a user dictionary for `ThaiTokenizer`
  and replaceable Hunspell dictionary suggestions.
* **Removed:** `NumericFieldStats`, as in Lucene.

The complete list, with the migration of each breaking change, is in
[`CHANGELOG.md`](CHANGELOG.md#040---2026-12-26), with a summary in the
[release notes](docs/releases/0.4.0.md).

## Index compatibility

Rucene writes Lucene 10.6.1's default codec (`Lucene104`) and its file formats,
headers, checksums and file names. The portability tests give the same
operations to both engines and compare the indexes file by file: they are equal
byte for byte wherever Lucene itself writes the same bytes twice, and each
engine reads, updates and merges the indexes of the other
(`tests/portability/index_interop.rs`). Indexes written by Lucene 10.5.0 to
10.6.0 with the same codec are read, updated and merged as Lucene 10.6.1 does;
Lucene 10.5.0 cannot read them after an update. Rucene reads only the formats
that Lucene 10.6.1's `lucene/core` and `lucene/codecs` read; formats that only
Lucene's `backward-codecs` module reads are not supported. The
`BEST_COMPRESSION` stored-fields mode is byte-identical to Lucene's only with
the `zlib-c` feature (see [Features](#features)). The details are in
[`specs/compatibility.md`](specs/compatibility.md).

## Performance

Rucene is compared with Lucene on Lucene's own benchmark: the `byTask`
algorithms of `lucene/benchmark/conf`, run unchanged by both engines through
[`tools/bench-compare`](tools/bench-compare/README.md). The figures are wall
time of Rucene divided by wall time of Lucene, on JDK 25, for the 28 algorithms
with a comparable total, one run per engine and host.

| Rucene | Lucene | Host | Total time | Geometric mean | Slowest algorithm |
|---|---|---|---:|---:|---|
| `e7abe366` (before 0.4.0) | 10.6.1 | Intel Core i5-9500T | 0.634 | 0.627 | `spatial` 1.03 |
| `e7abe366` (before 0.4.0) | 10.6.1 | Intel Core i5-10310U | 0.631 | 0.609 | `collation` 0.93 |
| `f22e657a` (release 0.3.0) | 10.5.0 | AMD Ryzen 9 5900HX | 0.733 | 0.704 | `collation` 0.97 |

`spatial` varies from run to run in both engines with the merges that the
flushes of its four threads start: over 16 runs of Rucene and 9 of Lucene on the
i5-9500T, Rucene takes 0.98 of the time of Lucene on average.

Release 0.4.0 contains later corrections (sprints 24 and 25), after which the 28
algorithms were not run again. Method, per-algorithm figures and caveats:
[release notes 0.4.0](docs/releases/0.4.0.md#performance-compared-with-lucene) and
[0.3.0](docs/releases/0.3.0.md#performance-compared-with-lucene).

## Crate library (Rust)

This project is a Cargo workspace of Rust library crates. The root package,
`rucene`, ports Lucene Core (`lucene/core`).

## Project structure

- `src/` — the `rucene` crate (`lucene/core`). Its top-level modules mirror Lucene Core's packages: `analysis`, `codecs`, `document`, `geo`, `index`, `internal`, `search`, `store`, `util`, plus `error`.
- `crates/` — the other twenty-two workspace members: fifteen ported Lucene modules, five ported third-party libraries (randomizedtesting, spatial4j, s2-geometry, NekoHTML, ICU4J) and two command-line examples:
  - `rucene-codecs` — `lucene/codecs` (the `org.apache.lucene.codecs.*` formats outside core);
  - `rucene-analysis-common` — `lucene/analysis/common` (see [Analysis: `rucene-analysis-common`](#analysis-rucene-analysis-common));
  - `rucene-queries` — `lucene/queries` (function queries and value sources, intervals, spans, payload queries, more-like-this);
  - `rucene-queryparser` — `lucene/queryparser` (classic, flexible, simple, surround, complex-phrase, extendable and XML query parsers);
  - `rucene-sandbox` — `lucene/sandbox`, limited to `FuzzyLikeThisQuery`;
  - `rucene-spatial3d` — `lucene/spatial3d` (Geo3D planar geometry and the `Geo3DPoint` field; see `specs/modules/spatial3d.md`);
  - `rucene-spatial-extras` — `lucene/spatial-extras` (spatial strategies, prefix trees, heatmaps; see `specs/modules/spatial-extras.md`);
  - `rucene-spatial-test-fixtures` — `lucene/spatial-test-fixtures` (random Geo3D shapes for the spatial tests);
  - `spatial4j` — LocationTech spatial4j 0.8, limited to the types `spatial-extras` and `benchmark` use (test helpers behind the `test-helpers` feature);
  - `s2-geometry` — s2-geometry-library-java 1.0.0, limited to the types `spatial-extras` uses;
  - `rucene-memory` — `lucene/memory` (`MemoryIndex`, the single-document in-memory index; see `specs/modules/memory.md`);
  - `rucene-highlighter` — `lucene/highlighter` (the original, fast vector, unified and match highlighters; see `specs/modules/highlighter.md`);
  - `rucene-facet` — `lucene/facet` (taxonomy, sorted-set, range, range-on-range and facet-set facets, drill-down and drill-sideways; see `specs/modules/facet.md`);
  - `rucene-benchmark` — `lucene/benchmark` (the `byTask` benchmark framework and the `quality` TREC evaluation; see `specs/modules/benchmark.md`);
  - `rucene-analysis-icu` — `lucene/analysis/icu` (ICU normalization, folding, segmentation, transforms and collation; see `specs/modules/analysis-icu.md`);
  - `rucene-replicator` — `lucene/replicator` (near-real-time replication of an index from a primary node to its replicas; the transport between the nodes is the application's, as in Lucene; see `specs/modules/replicator.md`);
  - `icu4j` — ICU4J 77.1, limited to the classes `analysis/icu` and `benchmark` use, with the ICU data they read (see `specs/modules/icu4j.md`);
  - `nekohtml` — NekoHTML 1.9.17, limited to the SAX HTML parser `benchmark` uses (with the Xerces-J and SAX types it needs; see `specs/modules/nekohtml.md`);
  - `randomizedtesting` — randomizedtesting 2.9.2 (`com.carrotsearch.randomizedtesting`), the runner of Lucene's tests;
  - `rucene-test-framework` — `lucene/test-framework`;
  - `rucene-cli-example` — not a Lucene module: the `rucene-cli` example, which indexes and searches the USGS earthquake catalog;
  - `rucene-cli-base` — not a Lucene module: the `rucene-base` example, one index per Portal BASE (Portuguese public procurement) entity with pt-PT accent-insensitive search.
- `tests/` — integration tests, portability tests (`tests/portability/`), fuzz tests (`tests/fuzz/`), and the Java oracle harness (`tests/fixtures/java-codec-harness/`).
- `docs/releases/` — release notes, one file per version.
- `specs/` — specifications: overview, architecture, compatibility, security, testing, workflow, and one file per module (`specs/modules/`).
- `tools/` — development tooling, not part of any crate:
  - `tools/kgsync/` — the fast, differential synchronisation of the project Knowledge Graph from the Rust and Java ASTs (see `tools/kgsync/README.md`);
  - `tools/bench-compare/` — runs one Lucene benchmark algorithm on Lucene and on Rucene and compares the reports (see `tools/bench-compare/README.md`);
  - `tools/test/` — the test-suite runner `run_suite.sh` and its stall watchdog;
  - `tools/gen/` — code generators (DFA tables, JDK collator and time-zone data) and the test-translation guide `J2R_GUIDE.md`.
- `knowledge-model.md` — the label and predicate model of the project Knowledge Graph.

## Building and testing

Prerequisites: Rust 1.100 or later (`rust-version` of every workspace crate).
On x86-64 Linux, `.cargo/config.toml` builds for `target-cpu=x86-64-v3`, so the
binaries require a CPU with AVX2, FMA and BMI2 (bit counts compile to `popcnt`
and the vectorised kernels use 256-bit AVX2 lanes, as Lucene's JIT emits on the
same hardware). It also keeps jumps within 32-byte boundaries, which Intel CPUs
of the Skylake family need to run them at full speed and which HotSpot does by
default. Cargo does not pass these flags on to the projects that depend on
`rucene`: to get the same speed there, set them in that project:

```toml
# .cargo/config.toml
[target.x86_64-unknown-linux-gnu]
rustflags = [
    "-C", "target-cpu=x86-64-v3",
    "-C", "llvm-args=-x86-branches-within-32B-boundaries",
]
```

```bash
cargo build                                   # the rucene crate
cargo test                                    # tests of the rucene package only
cargo test --workspace                        # tests of every workspace crate
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features
```

The full suite, as the release gates run it, is
`tools/test/run_suite.sh <out-dir>`: `cargo-nextest` runs every test of the
workspace in parallel, each test process memory-capped, with a stall
watchdog, and `cargo test -p randomizedtesting` runs beside it (see the
script's header for its requirements).

The root `Cargo.toml` declares no `default-members`, so `cargo build` and
`cargo test` without `--workspace` cover only the `rucene` package.

### Features

`default = ["std", "mmap"]`. The `zlib-c` feature links `flate2` against the C
zlib, which makes `BEST_COMPRESSION` stored fields byte-identical to Lucene's;
it requires a C compiler at build time. Without it the pure-Rust `zlib-rs`
backend is used, which reads every valid index alike but can differ from Lucene
on corrupted `BEST_COMPRESSION` data (see
[`specs/compatibility.md`](specs/compatibility.md)). `--all-features` enables
`zlib-c`, so the `clippy` command above needs a C toolchain.

### Java-oracle tests

Many integration and portability tests, and oracle tests of `rucene-codecs`
and `rucene-test-framework`, compare Rucene with Lucene 10.6.1 by running
Java. They fail, rather than skip, when Java is missing. They need:

- **A JDK on `PATH`** (`java`). Lucene 10.6.1 requires Java 21 or later; the
  committed oracle fixtures were produced with JDK 25.
- **Maven on `PATH`** (`mvn`). The tests that drive the harness in
  `tests/fixtures/java-codec-harness/` run `mvn -q compile exec:java` in that
  directory; its `pom.xml` depends on `lucene-core`, `lucene-demo`,
  `lucene-analysis-common` and `lucene-queryparser` 10.6.1.
- **The Lucene jars in the local Maven repository.** The tests that run
  `java` directly read `$HOME/.m2/repository/org/apache/lucene/lucene-core/10.6.1/lucene-core-10.6.1.jar`;
  the oracle tests of `rucene-codecs` and `rucene-test-framework` also read
  `lucene-codecs` and `lucene-test-framework` 10.6.1,
  `randomizedtesting-runner` 2.9.2, `junit` 4.13.1 and `hamcrest` 2.2 from the
  same repository. A few tests read an index of Lucene 10.5.0 or compare the
  two versions, and need the jars of 10.5.0 as well.

The vector oracles pin `lucene.useScalarFMA=false` on both sides themselves:
they pass `-Dlucene.useScalarFMA=false` to the JVM and set the environment
variable `lucene.useScalarFMA`, this port's form of that system property. No
manual setting is needed.

## Analysis: `rucene-analysis-common`

The crate `crates/rucene-analysis-common` ports Lucene 10.6.1
`lucene/analysis/common`: the analyzers, tokenizers, token filters and char
filters for many languages (the per-language packages, Snowball, hunspell,
compound words and hyphenation, synonyms, n-grams, shingles, patterns,
`CustomAnalyzer`, collation, and the rest), with the module's 134 SPI
factories. Its module tree mirrors the Java packages:
`org.apache.lucene.analysis.*` under `analysis` (the Java package
`analysis.in` is `analysis::r#in`, `in` being a Rust keyword),
`org.apache.lucene.collation.*` under `collation` and
`org.tartarus.snowball.*` under `tartarus`. Every type of the module carries
its port claim (`Equivalent to ...`).

### Using the analyzers and factories

An analyzer is used as its Java class is: `CatalanAnalyzer::new()`,
`CatalanAnalyzer::with_stop_words(set)` and
`CatalanAnalyzer::with_stem_exclusion_set(set, &exclusions)` are the three
Java constructors, and the `rucene::analysis::Analyzer` trait gives
`token_stream` and `normalize`.

The factories are found through `lucene-core`'s SPI entry points once the
crate is put "on the class path", as a Java application does by adding the
jar: reload the core registries with the crate's class loader, once per
process.

```rust
use rucene::analysis::factories::{
    reload_char_filters, reload_token_filters, reload_tokenizers, token_filter_for_name,
};
use rucene_analysis_common::spi;

reload_char_filters(spi::class_loader())?;
reload_token_filters(spi::class_loader())?;
reload_tokenizers(spi::class_loader())?;
// then `tokenizer_for_name`, `token_filter_for_name`, `char_filter_for_name`,
// the `*_lookup_class` functions and the `available_*` lists find every
// factory under its Lucene SPI name (case-insensitively), and
// `CustomAnalyzer::builder()` builds chains from them.
```

### JDK emulation

The module calls JDK behaviour that `rucene` does not emulate (locale-aware
case mapping and date parsing, `java.nio.charset` decoders,
`BreakIterator`, `Collator`, `Character.UnicodeBlock`, `java.util.regex`
matching, SAX parsing, and others). The crate's `jdk` module reproduces the
part of JDK 25 the module calls, from the JDK's specification and verified
against a JDK 25 oracle; no JDK code or data is copied (the JDK is GPL with
the Classpath Exception). Each emulation states at its point where it
differs from the JDK. The hyphenation pattern files are read with
`quick-xml` under a SAX-shaped reader.

**Thai dictionary.** `ThaiTokenizer` segments words with the JDK's Thai
dictionary, which is not shipped in this crate: it is read at run time, once
per process, from the run-time image (`lib/modules`) of a JDK installed on
the machine — `$JAVA_HOME` first, then the JDK of the `java` executable on
`PATH`. When neither is readable, the tokenizer falls back to the Thai word
list of ICU 79.1, embedded under the Unicode License V3; that list differs
from the JDK's, so Thai text can then split into different words than on
Lucene (see `jdk::break_dictionary`).

### Tests

The crate's tests port Lucene's test classes of the module onto
`rucene-test-framework` (one suite per Java class, run by the ported
randomized runner), with the test resources copied byte for byte under
`crates/rucene-analysis-common/tests/resources/`. The regular per-language
test classes are generated by `tools/translate/lang_tests.py` into
`tests/analysis_lang_generated/` (`--check` verifies the committed output).

Its Java-oracle tests (`tests/analysis_oracle*.rs`, `tests/spi_registry.rs`
and the JDK oracles) run Lucene 10.6.1 and compare every token attribute.
They fail, rather than skip, when a requirement is missing:

- **A JDK 25 on `PATH`** (`java`): the oracles launch Java source files
  directly (no Maven), and the JDK oracles compare with JDK 25's behaviour.
  The few oracles that need a class compiled into a Lucene package run
  `java -m jdk.compiler/com.sun.tools.javac.Main`, so a JRE with the
  `jdk.compiler` module suffices.
- **The Lucene jars in the local Maven repository**:
  `$HOME/.m2/repository/org/apache/lucene/lucene-core/10.6.1/lucene-core-10.6.1.jar`
  and `lucene-analysis-common-10.6.1.jar` beside it.

## Documentation

* [`CHANGELOG.md`](CHANGELOG.md): every change, with its evidence.
* [`docs/releases/`](docs/releases/): release notes, with test evidence and
  benchmark results.
* [`specs/`](specs/): the project's specifications.
* API documentation: `cargo doc --no-deps --open`. Public items name their
  Lucene equivalent where one exists; the Lucene 10.6.1 documentation
  describes the behaviour they reproduce.

## License

Rucene is licensed under the [MIT License](LICENSE). It contains code
translated from Apache Lucene and from other third-party projects, and
resources copied from them; their attributions are in [`NOTICE`](NOTICE), and
the Apache License 2.0 text is in [`licenses/Apache-2.0.txt`](licenses/Apache-2.0.txt).
The ICU4J port carries the Unicode License V3
([`crates/icu4j/LICENSE`](crates/icu4j/LICENSE)).

## Acknowledgements

Rucene is a translation of [Apache Lucene](https://lucene.apache.org/), by
the Apache Software Foundation and the Lucene contributors. Its design,
algorithms, file formats and tests are Lucene's.

## Reference

- Apache Lucene 10.6.1 source: <https://github.com/apache/lucene/tree/releases/lucene/10.6.1/lucene/core>
- Apache Lucene 10.6.1 documentation: <https://lucene.apache.org/core/10_6_1/index.html>
- Apache Lucene 10.6.1 Javadoc: <https://lucene.apache.org/core/10_6_1/core/index.html>
