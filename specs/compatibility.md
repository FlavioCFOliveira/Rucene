# Rucene — Index-File Compatibility Specification

**Spec ID:** COMPAT  
**Scope:** File formats, codecs, headers, checksums, validation methodology, and portability tests.

## 1. Compatibility goal

Rucene must be able to:

1. **Read** index directory trees written by Apache Lucene Core 10.6.1 using its default codec.
2. **Write** index directory trees that Apache Lucene Core 10.6.1 can read back using its default codec.
3. **Read** index directory trees written by Apache Lucene Core 10.5.0, whose default codec is also `Lucene104` (see [2.2](#22-reading-indexes-of-lucene-1050)).

The validation compares **complete directory trees** (file lists, names, headers, checksums, and payloads) produced by identical operations in both implementations.

## 2. Format scope

- **Default codec:** `Lucene104` and its bundled sub-formats (postings, stored fields, term vectors, doc values, points, vectors).
- **Legacy codecs:** not supported in the initial phase. Rucene may refuse to open indexes written by older codecs, matching the stance that only the formats of `lucene/core` and `lucene/codecs` 10.6.1 are targeted.
- **Format versions:** exact versions used by Java Lucene Core 10.6.1; no deviation is permitted without a portability test proving interchange.

### 2.1 Formats changed between Lucene 10.5.0 and 10.6.1

The codec name, `Lucene104`, does not change. Two formats have a new version; every other file format of `lucene/core` and `lucene/codecs` keeps its version.

| File | Version in 10.5.0 | Version in 10.6.1 | Change |
|---|---|---|---|
| `segments_N` | 10 (`VERSION_86`) | 11 (`VERSION_10_6`) | Each segment entry ends with `DocValuesOverlays` |
| `.dvd`, `.dvm`, `.dvs` | 2 (`VERSION_SKIPPER_MAX_VALUE_COUNT`) | 3 (`VERSION_DISI_SEPARATE_FILE`) | The `IndexedDISI` of every sparse field leaves `.dvd` |
| `.dvp` | none | 3 | New file, codec name `Lucene90DocValuesDISI`: the `IndexedDISI` of every sparse field |

**`DocValuesOverlays`** follows `UpdatesFiles` in each segment entry of `segments_N`. All integers are big-endian:

```text
DocValuesOverlays --> OverlayCount, <FieldNumber, BaseGen, DeltaCount, DeltaGen^DeltaCount>^OverlayCount
OverlayCount, FieldNumber, DeltaCount --> Int32
BaseGen, DeltaGen                     --> Int64
```

- An entry records, for one field with incremental doc-values updates, the generation of the base column and the generations of the sparse deltas laid over it at read time, newest first.
- `OverlayCount` is 0 for a segment without overlays. Overlays are written only when `IndexWriterConfig::set_max_doc_values_overlays` is given a value above 0; the default is 0.

**`.dvp`** is written for every segment and every doc-values generation that has a `.dvd` file. In `.dvm`, `docsWithFieldOffset` and `docsWithFieldLength` of a sparse field address `.dvp` since version 3, and `.dvd` before it. The versions in the headers of `.dvm` and `.dvp` must be equal.

Sources: `SegmentInfos.java`, `Lucene90DocValuesFormat.java`, `Lucene90DocValuesConsumer.java` and `Lucene90DocValuesProducer.java` of tag `releases/lucene/10.6.1`; in Rucene, `src/index/segment_infos.rs` and `src/codecs/lucene90/doc_values.rs`.

### 2.2 Reading indexes of Lucene 10.5.0

- `segments_N` is read in versions 9 to 11. In versions 9 and 10 no segment has overlays.
- Doc values are read in versions 0 to 3. Below version 3 the `IndexedDISI` is read from `.dvd`, and no `.dvp` file is expected.
- An index of Lucene 10.5.0 can be updated. The new commit is written in version 11, and its new doc-values files in version 3.
- **The reverse does not hold.** Lucene 10.5.0 and Rucene 0.3.0 accept `segments_N` in versions 9 and 10 only, so they refuse an index once Rucene has committed to it in version 11.

| Test | What it proves |
|---|---|
| `rucene_reads_an_index_of_lucene_10_5_0` (`tests/portability/index_interop.rs`) | `CheckIndex` finds the index clean, and the query set gives the answers of Lucene 10.5.0 |
| `doc_values_of_a_10_5_0_segment_read_as_lucene_reads_them` (`tests/portability/doc_values.rs`) | Doc values whose `IndexedDISI` is in `.dvd` read as Lucene 10.5.0 reads them |
| `a_10_5_0_index_is_read_and_updated_as_lucene_does` (`tests/doc_values_overlays_portability.rs`) | An overlay over a 10.5.0 generation is written and read as Lucene 10.6.1 does |
| `a_version_9_segments_file_has_no_overlays` (`tests/doc_values_overlays_portability.rs`) | A `segments_N` file of version 9 is read |
| `rucene_reads_the_matrix_fields_of_lucene_10_5_0`, `rucene_reads_the_matrix_vectors_of_lucene_10_5_0` (`tests/portability/index_interop.rs`) | Every field kind and vector encoding of a 10.5.0 index reads as Lucene 10.6.1 reads it |
| `rucene_rewrites_an_index_of_lucene_10_5_0_in_the_10_6_1_format`, `rucene_rewrites_the_vectors_of_lucene_10_5_0_as_lucene_10_6_1_does` (same file) | A merge of a 10.5.0 index writes the files Lucene 10.6.1 writes |
| `lucenes_backward_indexes_*`, `lucenes_sorted_backward_indexes_*` (same file) | The twelve backward-compatibility indexes Lucene ships for 10.5.0 to 10.6.0 open, verify, update and merge |

### 2.3 Certification against Lucene 10.6.1

Task #783 certified both directions. `tests/index_ops` gives the same operations to both engines; `tests/portability/index_interop.rs` compares the results.

- **Byte equality.** The files of both engines are equal wherever Lucene writes the same bytes on every run. Exceptions: random segment and commit ids, and what depends on them; the order of doc-values generations when one commit updates several fields, which Lucene salts per JVM (`Map.copyOf`, `FrozenBufferedUpdates.java:105`).
- **`BEST_COMPRESSION`.** Its stored fields are equal byte for byte with the `zlib-c` feature. The default backend, `zlib-rs`, deflates into other valid bytes that Lucene reads.
- **Overlays.** Each engine updates and merges an index with doc-values overlays that the other wrote.

## 3. Byte-level requirements

The following metadata must match byte-for-byte for the same logical operation:

- File names and directory layout (`segments_N`, `.si`, `.fdx`, `.fdt`, `.tim`, `.tip`, `.doc`, `.pos`, `.pay`, `.dvd`, `.dvm`, `.dvs`, `.dvp`, `.vec`, `.vem`, etc.).
- File headers and version magic numbers.
- Checksum algorithms (`CRC32` / `CRC32C` as used by Lucene).
- Segment info (`SegmentInfo`) serialization.
- Codec footer format.

`BEST_COMPRESSION` stored fields depend on the zlib library, as they do in Lucene, whose output follows the zlib the JVM is linked against:

- With the default `zlib-rs` backend, Lucene reads every byte Rucene writes and Rucene reads every byte Lucene writes, but the compressed payloads, and the length prefixes that record their sizes, can differ. With the `zlib-c` feature they are byte-identical when Rucene and the JVM use the same zlib.
- On corrupted data the default backend can leave other bytes than Java's zlib in the part of the buffer past the inflated output, which Lucene reads too. Of 19,626 reads of corrupted chunks compared with Lucene 10.6.1, 65 reads of one `BEST_COMPRESSION` chunk differed. With `zlib-c` all of them were equal.

Non-deterministic elements (timestamps, segment generation counters, checksum random salts) are compared after normalization or excluded from strict byte comparison as documented per file type.

## 4. Validation methodology

1. Generate reference indexes using the official Apache Lucene Core 10.6.1 distribution or pre-compiled artefacts.
2. Perform the same indexing operation in Rucene.
3. Compare the resulting directory trees file by file using a deterministic binary diff harness.
4. Run round-trip tests: Java → Rucene → Java and Rucene → Java → Rucene.

## 5. Reference data

- Reference indexes are produced from pre-compiled Java Lucene 10.6.1 artefacts.
- Fixture generation scripts live under `tests/fixtures/` and are documented in `tests/fixtures/README.md`.
- Fixtures are versioned alongside the crate so that regression tests remain reproducible.

## 6. Durability semantics

Rucene must match Java Lucene's durability semantics:

- `IndexWriter.commit()` follows the same two-phase commit and `fsync` ordering.
- Partial writes and crashes leave the index in a recoverable state consistent with Java Lucene behavior.
- File metadata operations are atomic across all `Directory` implementations.

## 7. Acceptance criteria

A module is considered compatible when:

- At least one round-trip portability test passes for its primary output files.
- `cargo test` includes a test that fails if byte output diverges from the reference fixture.

## 8. Java codec harness

The reusable reference-index generator lives under
`tests/fixtures/java-codec-harness`. It is a Maven project that depends on
Apache Lucene Core 10.6.1 (plus `lucene-demo`, `lucene-analysis-common` and
`lucene-queryparser`) and writes deterministic indexes using `IndexWriter` with
`Lucene104Codec`. The Maven property `-Dlucene.version=10.5.0` runs it on Lucene
10.5.0 instead; the tests take both versions from `tests/jvm_fixture/mod.rs`.

### 8.1 Manual usage

```bash
cd tests/fixtures/java-codec-harness
mvn -q compile exec:java \
  -Dexec.mainClass=org.apache.lucene.rucene.codec.CodecIndexWriter \
  -Dexec.args="/tmp/rucene-ref-index text"
```

The second argument is the *document shape*. Supported shapes:

| Shape        | Fields exercised                              |
| ------------ | --------------------------------------------- |
| `text`       | `StringField`, `TextField`                    |
| `docvalues`  | numeric, sorted, sorted-set, binary doc-values |
| `points`     | `IntPoint`, `LongPoint`, `FloatPoint`, `DoublePoint` |
| `vectors`    | `KnnFloatVectorField`                         |
| `stored`     | `StoredField`                                   |
| `termvectors`| text field with term vectors enabled          |

### 8.2 Adding a new shape

1. Open `tests/fixtures/java-codec-harness/src/main/java/org/apache/lucene/rucene/codec/CodecIndexWriter.java`.
2. Add a new `case` in `writeDocuments` and a new `write*Documents` helper that
   adds deterministic documents to the `IndexWriter`.
3. Keep the number of documents and field values deterministic so that the
   generated index is byte-identical across runs.
4. Add the shape name to the integration test in `tests/portability/codecs.rs`
   (`java_harness_supports_all_document_shapes`) so it is exercised by `cargo test`.
5. When Rucene can write the same shape, add a round-trip test that calls
   `assert_directories_equal` to compare the Java reference tree with the
   Rucene-produced tree.

### 8.3 Automated invocation

The integration test target `portability_codecs` compiles and runs the harness
automatically:

```bash
cargo test --test portability_codecs
```

`portability_codecs` validates the reference side only: the harness produces a
deterministic, well-formed Lucene index for every supported shape. It makes no
byte comparison of whole directories, because the files carry per-segment
random ids; its helper `assert_directories_equal` is unused.

Rucene's output is compared with Lucene's by these tests:

| Test file | What it compares byte for byte with Lucene 10.6.1 |
|---|---|
| `tests/portability/stored_fields.rs` | the stored-fields files (`.fdt`, `.fdx`, `.fdm`) |
| `tests/portability/term_vectors.rs` | the term-vectors files |
| `tests/portability/norms.rs` | the norms files |
| `tests/portability/doc_values.rs` | the doc-values files (`.dvd`, `.dvm`, `.dvs`, `.dvp`) |
| `tests/doc_values_overlays_portability.rs` | every file of indexes with doc-values updates and overlays, `segments_N` included |
| `tests/portability/points.rs` | the points files |
| `tests/portability/bkd_writer_layout.rs` | the files `BKDWriter` writes through `add()` and `finish()` |
| `tests/portability/vectors.rs` | the kNN-vectors files |
| `tests/portability/scalar_quantized_vectors.rs` | the files of `Lucene104ScalarQuantizedVectorsFormat` and its raw delegate |
| `tests/portability/indexing_chain.rs` | the postings files |
| `tests/portability/seal_bytes.rs` | the three files that seal a flushed segment: `.fnm`, the compound file and `.si` |

Whole indexes are exchanged by `tests/portability/index_interop.rs`: Rucene and
Lucene write the same corpus, each side opens the other's index, runs
`CheckIndex` at its maximum level and runs the same query set, and the reports
must agree.

The formats of `lucene/codecs` are compared by
`crates/rucene-codecs/tests/*_oracle.rs`. Their `*writes_lucenes_bytes` tests
check that Rucene writes the same file listing as Lucene and every file of the
format under test byte for byte, once Lucene's segment id is replaced by
Rucene's (`crates/rucene-codecs/tests/oracle/mod.rs`,
`assert_writes_lucenes_bytes`).
