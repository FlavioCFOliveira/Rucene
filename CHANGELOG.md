# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
Each entry names the evidence behind it: a knowledge-graph (KG) query (run with
`python3 tools/kg/ask.py` up to 0.1.0, with `rmp graph client` since), a test file, or
an `rmp` task or sprint of the `rucene` roadmap.

## [Unreleased]

The reference version moves from Lucene 10.5.0 to **Lucene 10.6.1** (sprint 23
of the `rucene` roadmap, tasks #692–#786). Task #692 compared the two releases
and gave every change of a ported module a task. Lucene changes to modules
Rucene does not port, such as `join`, `grouping`, `monitor`, `expressions` and
`sandbox` outside `FuzzyLikeThisQuery`, have no counterpart here. The log of
each task names the tests that prove its entry.

Sprint 24 (tasks #787–#802) adds the port of the `lucene/replicator` module, as
the crate `rucene-replicator`. Sprint 25 (from task #803) corrects what that port
exposed in the `rucene` crate.

**Breaking changes.** The index format and the public API change incompatibly:
see [Changed — index format](#changed--index-format),
[Changed — breaking API changes](#changed--breaking-api-changes)
and [Migration from Lucene 10.5 to Lucene 10.6](#migration-from-lucene-105-to-lucene-106).
The API changes were found by comparing the rustdoc output of `cb0bea7d` and
`554223c2` for every workspace crate, and from the later commits up to
`e7abe366`. Those of sprint 24 come from the commits `bc59f6fe` and `01ef65b2`.

### Added — new API

* **`rucene-replicator`**, a new crate: the port of `lucene/replicator`, which
  keeps replicas of an index up to date by copying the files of each
  near-real-time point from a primary node. It holds every type of
  `org.apache.lucene.replicator.nrt` and, as Lucene, no transport: the
  application implements `PrimaryNode::pre_copy_merged_segment_files`, and
  `ReplicaNode::new_copy_job`, `launch` and `send_new_replica`. A Rucene replica
  follows a Lucene 10.6.1 primary, and the reverse. See
  [`specs/modules/replicator.md`](specs/modules/replicator.md). #787–#801
  (`d9b62287`, `0e27a7d0`).
* **`SharedSegmentInfos`** (`rucene::index`): a handle on one `SegmentInfos` that
  a reader and its caller share, as they share the object in Java. Its `commit`
  holds no lock while it writes and syncs the file. #788 (`bc59f6fe`,
  `01ef65b2`).
* **`util::nano_time`**, the port of `System.nanoTime()`: on Unix, processes of
  one host can compare its values. #789 (`bc59f6fe`).
* **`util::print_stream::print_stack_trace`**, the port of
  `Throwable.printStackTrace(PrintStream)`. #789 (`bc59f6fe`).
* **`LeafReader::into_segment_reader`** gives a shared leaf reader as a shared
  `SegmentReader` when it is one; the default returns `None`. #789 (`bc59f6fe`).
* **Incremental doc-values updates**, off by default.
  `IndexWriterConfig::set_max_doc_values_overlays(n)` with `n` above 0 writes an
  update that only sets values as a sparse overlay, instead of rewriting the
  column, and folds the overlays of a field when `n` have accumulated. New
  types `OverlayNumericDocValues`, `OverlayBinaryDocValues`,
  `OverlaySortedNumericDocValues` and `DocValuesOverlayMerger`. #700, #701
  (`4f9cb8d9`, `bab1b27c`, `6c301c98`).
* **`IndexWriter::update_sorted_numeric_doc_value`**: sets one value on every
  document that matches a term, on single- and multi-valued fields. #702
  (`4f9cb8d9`).
* **`BinaryDocValues::binary_values`** reads the values of many documents in one
  call. #754 (`bab1b27c`).
* **`StableTflSimilarity`** estimates term rarity from the term length and the
  document length instead of corpus statistics. #777 (`8f241508`).
* **`CachingCollectorManager`** runs a caching collector over a concurrent
  search. #775 (`992bc745`, `536af47d`).
* **`FloatVectorSimilarityQueryAdaptive`, `FloatVectorSimilarityQueryExplicit`**
  and their `Byte` counterparts, with `ExplicitVectorSimilarityCollector`; see
  [the migration](#vector-similarity-queries-name-their-kind). #731 (`992bc745`).
* **Explanations of KNN misses**: `NoMatchExplainer` and
  `DocAndScoreQuery::with_explainer` say why a document is not among the KNN
  results. #732 (`992bc745`).
* **`KnnVectorsReader::get_vector_count`** returns the number of vectors of a
  field. #729 (`c7262a09`).
* **`FlatVectorsWriter::merge_one_flat_vector_field_for_merge_scorer`** and
  `MergeScorerData` prepare the merge scorer while the vectors are written. A
  writer that wraps another one must forward the method. #727 (`b70fdf76`).
* **Batch methods on iterators**: `DocIdSetIterator::into_array`,
  `TwoPhaseIterator::apply_mask` and
  `SortedDocValues::ordinal_range_into_bit_set`. #758, #765, #771 (`ea142de8`,
  `bab1b27c`).
* **`CaseFoldingFilter`** (`rucene`) and `CaseFoldingFilterFactory`
  (`rucene-analysis-common`): Unicode simple case folding without ICU. #745
  (`8f241508`).
* **Thai analysis** (`rucene-analysis-common`): `ThaiCharFilter`,
  `ThaiNormalizationFilter`, `ThaiRepeatFilter` and their factories (SPI names
  `thai`, `thaiNormalization`, `thaiRepeat`); a user dictionary and a buffer
  size for `ThaiTokenizer` (`new_thai_tokenizer_with_dictionary`, factory
  arguments `dictionary` and `bufferSize`). #747, #748 (`8f241508`).
* **Hunspell** (`rucene-analysis-common`): `DictionarySuggester` replaces the
  source of dictionary suggestions, through
  `Suggester::with_dictionary_suggester`. `Dictionary`-level types
  `FlyweightEntry`, `SuggestibleEntryCache` and `WordCase` become public. #750
  (`8f241508`, `be3d31d7`).
* **`FrequentTermsSpanBooleanQueryRewrite`** (`rucene-queries`) expands a
  `SpanMultiTermQueryWrapper` to its most frequent terms only. #719 (`81b5236e`).
* **`NoReuseHint`**, a file-open hint for files that are not worth keeping in
  memory, and `IndexInput::is_efficient_for`. #736, #737 (`20a8cc18`,
  `c7262a09`).
* **`Version`** constants 10.5.1, 10.5.2, 10.6.0 and 10.6.1; `Version::LATEST` is
  10.6.1. #694 (`49b4ab62`).
* **Others:** `Status::broken_segment_name` and
  `LuceneError::corrupt_segment_info` (#707); `LeafFieldComparator::disable_skipping`
  (#713); `DocIdSetBuilder::expect_more` (#774);
  `SysGlobals::sysprop_use_square_brackets_for_args` of `randomizedtesting`
  (#695).

### Changed — index format

* **`segments_N` is written in version 11** (`VERSION_10_6`), which records the
  doc-values overlays of each segment. Versions 9 and 10 are still read. #697
  (`4f9cb8d9`).
* **Doc values are written in version 3**: the `IndexedDISI` of every sparse
  field moves from `.dvd` to a new file, `.dvp`. Versions 0 to 2 are still read.
  #698 (`4f9cb8d9`).
* **Indexes of Lucene 10.5.0 are read** and can be updated. **Lucene 10.5.0 and
  Rucene 0.3.0 cannot open an index** once this version has committed to it.
  Keep a copy of the index if you need to go back.
* **Certified in both directions**: the same operations give the same files in
  Rucene and in Lucene 10.6.1, and the twelve backward-compatibility indexes of
  Lucene 10.5.0 to 10.6.0 open, update and merge as in Java; see
  [`specs/compatibility.md`](specs/compatibility.md#23-certification-against-lucene-1061).
  #783 (`5cba7b3d`).

The layout of both formats is in
[`specs/compatibility.md`](specs/compatibility.md#21-formats-changed-between-lucene-1050-and-1061).
The codec name stays `Lucene104`.

### Changed — breaking API changes

**Changes that come from Lucene 10.6.1**

* **`FloatVectorSimilarityQuery` and `ByteVectorSimilarityQuery`** can no longer
  be constructed; see [the migration](#vector-similarity-queries-name-their-kind).
  #731.
* **`NumericFieldStats` and `Stats` are removed**, without a replacement: Lucene
  withdrew them, because points and doc values encoded differently gave wrong
  range results. #712 (`ea142de8`).
* **`reader_util::partition_by_leaf`** takes the global document ids
  (`&[i32]`) instead of `&[ScoreDoc]`, and returns `PartitionedHits`: the ids per
  leaf and their positions in the input. #776 (`992bc745`).
* **`KnnCollectorManager::new_collector`** returns `Option<Box<dyn
  KnnCollector>>`: a manager may have nothing to collect in a leaf.
  **Migration:** wrap the collector in `Some`. #733 (`992bc745`).
* **`CaseFolding`** of `util::automaton` is renamed `CaseExpansion`, and its
  module `case_folding` is `case_expansion`. #745 (`8f241508`, `62a7a36e`).
* **`KnnVectorsReader::finish_merge`** takes `&self`; `StoredFieldsReader` has a
  `finish_merge` too. **`FlatVectorsReader::clone_flat_reader`** is removed. #708,
  #739, #740 (`c7262a09`).
* **`MemorySegmentIndexInput::update_io_context` and the `with_access_hint`
  constructors** of the flat and quantized vector readers are removed: a merge
  opens inputs of its own, and hints travel in the `IOContext`. #736, #740
  (`c7262a09`).
* **Directories are shared**: `SegmentReadState::new` and `with_suffix`,
  `StoredFieldsFormat::fields_reader`, `SegmentDocValues` and
  `SegmentDocValuesProducer` take an `Arc<dyn Directory>` or a reference to one,
  instead of `&dyn Directory`. #735, #739 (`c7262a09`).
* **`FlatFieldVectorsWriter`** shares its data: `vectors` returns `Arc<dyn
  VectorList<T>>` and `docs_with_field_set` returns `Arc<DocsWithFieldSet>`;
  `vector_count` and `vector_at` are removed. #724, #727 (`48a40b3b`).
* **Deprecated:** `VectorValueSource` and `MultiValueSource` of `rucene-queries`.
  #753 (`81b5236e`).

**Changes that remove a difference between the port and Java**

* **Analysis factories take a `JavaHashMap<String>`** instead of
  `std::collections::HashMap<String, String>`: the constructors of the factories,
  the accessors of `AbstractAnalysisFactory`, `tokenizer_for_name`,
  `token_filter_for_name`, `char_filter_for_name` and the `*_map` methods of the
  `CustomAnalyzer` builder. The arguments keep the order of a Java `HashMap`,
  which error messages show. **Migration:** build a
  `rucene::util::java_collections::JavaHashMap` with `new` and `insert`, or
  `collect` it from `(String, String)` pairs (`cdd6cb7c`).
* **`AbstractAnalysisFactory::get_pattern`** returns a `JavaPattern`;
  `get_java_pattern` is removed (`cdd6cb7c`).
* **`DocIdSet::iterator`** returns `Result<Option<Box<dyn DocIdSetIterator>>>`;
  `None` is Java's `null`, an empty set. `CacheAndCount::iterator` follows, and
  its `iterator_or_null` is removed (`cdd6cb7c`).
* **Automata are shared**: the constructors of `AutomatonQuery`,
  `CompiledAutomaton`, `RunAutomaton`, `ByteRunAutomaton`,
  `CharacterRunAutomaton` and `NFARunAutomaton` take `impl Into<Arc<Automaton>>`,
  so a plain `Automaton` still compiles; their getters return
  `&Arc<Automaton>`, and `AutomatonQuery::get_compiled` returns
  `&CompiledAutomaton` without a lock. `QueryVisitor::consume_terms_matching`
  receives `Option<Arc<ByteRunAutomaton>>`. #779 (`f0b52e51`).
* **KNN fields** accept a `VectorValue`: `KnnFloatVectorField` and
  `KnnByteVectorField` take `impl Into<VectorValue>`, which can share the
  caller's vector without a copy (`b8a51b55`).
* **`DocAndScoreQuery::create_doc_and_score_query`** takes the reader instead of
  the searcher, and `CachingCollector::replay` no longer takes the leaves. #732,
  #775 (`b8a51b55`, `536af47d`).
* **`PatienceKnnVectorQuery`**: `delegate`, `get_field` and `get_filter` return
  owned values (`b8a51b55`).
* **`Decompressor::decompress`** takes `i32` lengths and offsets, as Java's
  `int`, instead of `usize`. #741 (`48a40b3b`).
* **`IOUtils::get_decoding_reader`** returns a `DecodingReader`, which decodes as
  it reads, instead of a `Cursor<String>` (`bf697a38`).
* **`RamUsageEstimator`**: `size_of_accountable` and `size_of_accountables` accept
  absent values; `shallow_size_of_instance<T>` is removed. #746 (`81b5236e`,
  `bf697a38`).
* **`DocValues::empty_sorted_numeric` and `empty_sorted_set`** return singletons;
  `EmptySortedNumericDocValues` and `EmptySortedSetDocValues` are removed. #711
  (`bab1b27c`).
* **Index internals that are public:** `SegmentInfos::set_info_stream` takes a
  `PrintStream`; `OneMerge::total_num_docs` returns `i32`;
  `FrozenBufferedUpdates::new` and `apply`, `ReadersAndUpdates::new`,
  `ReaderPool::new`, `FlushByRamOrCountsPolicy` and the crate's
  `directory_reader::IndexWriter::nrt_is_current` changed their signatures
  (`0661df25`, `4f9cb8d9`, `bf697a38`, `23893746`).
* **`rucene-queryparser`**: the overridable methods of `MultiFieldQueryParser` are
  in the new trait `MultiFieldQueryParserOps`, and
  `QueryParserBaseOps::add_multi_term_clauses` is removed. #716 (`32070d8d`,
  `81b5236e`).
* **`rucene-analysis-common`**: `SegmentingTokenizerBaseLogic::set_next_sentence`
  receives `&Arc<[u16]>`; `Suggester::with_suggestible_entry_cache` returns the
  suggester instead of a `Result` (`8f241508`, `be3d31d7`).
* **`rucene-highlighter`**: `wrap_byte_run_automaton` takes
  `Option<Arc<ByteRunAutomaton>>` (`f0b52e51`).
* **`PhraseQueue`** and its module `search::phrase_queue` are no longer public,
  as Java's class is package-private. #786 (`a1df5a40`).
* **`rucene-benchmark`**: `DocMakerClass::make_document` and
  `make_document_of_size` return `Arc<Document>`, the document the maker reuses,
  as in Java; `PerfRunData::get_doc_maker` returns a reference. #786
  (`ee68d901`).
* **`StandardDirectoryReader::segment_infos`** returns `&SharedSegmentInfos`
  instead of `&SegmentInfos`: the object the reader holds. **Migration:** call
  `lock()` to read it, or `snapshot()` for a copy. #788 (`bc59f6fe`).
* **`StandardDirectoryReader::open_with_segment_infos`** takes the old readers as
  `Option<&[Arc<dyn LeafReader>]>` instead of `Option<&[Arc<SegmentReader>]>`,
  and raises Java's `ClassCastException` for one that is not a `SegmentReader`.
  It takes the infos as `impl Into<SharedSegmentInfos>`, so a `SegmentInfos`
  still compiles; a `SharedSegmentInfos` stays shared with the reader.
  **Migration:** pass the leaf readers of the old reader as they are. #788, #789
  (`bc59f6fe`).
* **`util::file_deleter::FileDeleter`**: its methods take `&self`;
  `get_all_files` yields `String`; `get_unrefed_files` returns a `Result`, which
  is Java's `ConcurrentModificationException` when the messenger changes the
  tracked files during the call (`01ef65b2`).
* **`IndexReaderCore::dec_ref_with_close`** is removed: Lucene has no such
  method, nothing called it, and it did not notify the closed listeners.
  **Migration:** call `IndexReader::dec_ref`, which runs `do_close`. #804.

Methods with default bodies were added to `KnnVectorsReader`, `LeafReader`,
`DocIdSetIterator`, `TwoPhaseIterator`, `Scorer`, `SlotComparator`, `Bits`,
`DataInput`, `IOContext`, `FileOpenHint` and the vector-value traits.
Implementors need no change, but a type that wraps another one must forward
them to keep the behaviour and the speed of the wrapped type.

### Changed — behaviour that follows Lucene 10.6.1

* **Thai analysis** produces different terms, and the default stop list changes;
  see [the migration](#thai-analysis-produces-different-terms). #747, #748.
* **Compound-word filters** give the subwords they extract the type `subword`.
  #749 (`8f241508`).
* **Classic query parsers:** the default operator applies to the terms an analyzer
  splits out of one word, and several words in a row form one clause of their
  own. An `AND` search no longer returns documents that lack some of the words.
  #716 (`81b5236e`).
* **`FixedShingleFilter`** adds the position increments of skipped tokens to the
  next shingle. #717 (`81b5236e`).
* **Contradictory boolean queries:** a `BooleanQuery` is rewritten to
  `MatchNoDocsQuery` also when its `MUST_NOT` clause equals a `MUST` clause inside
  a `BoostQuery` or a `ConstantScoreQuery`. #767
  (`992bc745`).
* **KNN explanations** give a reason for each document that does not match. #732.
* **`UAX29URLEmailTokenizer`** recognises the top-level domains of Lucene 10.6.1.
  #696 (`49b4ab62`).
* **`CheckIndex`** names the segment whose `.si` file cannot be read. #707
  (`4f9cb8d9`).
* **`IndexWriter`** refuses a binary doc-values update of an index-sort field
  (#703), and `add_batch` refuses non-finite vectors and, with cosine similarity,
  zero vectors (#705) (`4f9cb8d9`).
* **Memory estimates** of boxed values, automaton queries, `PointInSetQuery` and
  HNSW writers follow Lucene 10.6.1. #728, #746, #779.

### Changed — ported optimisations

These optimisations of Lucene 10.6.x are ported:

* **Merging:** source HNSW graphs are reused under per-field formats (#721);
  the repair of a reused graph runs on the merge workers (#723); quantized
  vectors are merged without reading the raw vectors back (#727); merges read
  stored fields and raw vectors through sequential inputs of their own (#738,
  #739, #740); live documents are masked by words (#763).
* **Doc values:** ranges over GCD-encoded, fixed-cardinality and sorted-ordinal
  columns are evaluated in bulk (#756, #757, #758), as are the values a
  single-valued view wraps (#755).
* **Search:** batches in constant-score, two-phase, `MUST_NOT` and cached-filter
  clauses (#761, #765, #766, #771, #772); filters are applied before scoring in
  top-k disjunctions (#768); `WANDScorer` skips blocks inside conjunctions
  (#770); string sorts skip documents with missing values (#762).
* **Vectors:** 4-bit vectors are unpacked with vector instructions (#734).
* **Facets:** `DirectoryTaxonomyReader` does not open the taxonomy index when every
  ordinal is in its cache (#752).
* **Analysis:** Hunspell dictionaries load with fewer allocations (#751).

Work that only the port did, and Lucene does not, is gone (#786):

* **Filtered disjunctions** take no lock per doc value and make no dynamic call
  per filtered document (`554223c2`, `8fa65048`).
* **Phrases:** `PhraseScorer` holds its matcher by concrete type, and the queue of
  a sloppy phrase compares integers (`a1df5a40`).
* **Doc-values ranges** decode packed values in groups, with one range check per
  run (`a1df5a40`).
* **Conjunctions of terms and phrases** read the core's postings directly, a
  phrase reads the norm of a document once, and byte norms are read eight
  documents at a time (`2e0f1133`).
* **`rucene-benchmark`** reads tokens without taking 155 locks per document, and
  copies the text of line files in blocks (`ee68d901`).

The builds of this repository keep jumps within 32-byte boundaries on x86-64
Linux, as HotSpot does on the Intel CPUs that need it: 5 to 6 % less total time
over the same algorithms. Projects that depend on `rucene` set the flag
themselves (see [`README.md`](README.md#building-and-testing)). #786
(`e7abe366`).

On the 28 comparable algorithms of `lucene/benchmark/conf`, Rucene takes 0.634
(Intel Core i5-9500T) and 0.631 (Intel Core i5-10310U) of the total wall time of
Lucene 10.6.1 on JDK 25, at `e7abe366`.

### Fixed — defects

Behaviour that Lucene corrected after 10.5.0, and that Rucene now follows:

* **Wrong hits or counts:** doc-values ranges on sorted indexes, on multi-valued
  fields and with document blocks (#710, #711, #712); early termination decided
  once for all segments (#713); `SortedSetSelector` wrappers that consumed
  ordinals twice (#714); overflow in GCD-encoded ranges (#756).
* **Wrong scores:** quantized vectors without raw floats (#724); cosine query
  vectors in merges (#725); deleted vectors in merged centroids (#726);
  `DistributionSPL` no longer returns negative zero (#778).
* **Failures:** flush of a sorted index after a rejected document (#704); a
  document whose field finish fails keeps its stored fields and loses its term
  vectors (#706); span queries masked as a field that no document indexes (#718);
  LZ4 offsets before the start of the output are reported as corruption (#744).
* **Merges:** `finish_merge` runs after every merge, failed ones included (#708);
  HNSW merges stop when the merge is aborted (#722); reused graphs are repaired
  after deletions (#723); the join set follows the degree of each node (#720).
* **Resources:** a new shared arena survives the close of an older one (#742);
  failed copies remove their temporary files (#743).
* **Unbounded work:** `BlockMaxConjunctionBulkScorer` stops at `maxDoc` (#769);
  the run scan of `BitSetIterator` is bounded (#764); bulk scorers skip empty
  ranges (#715).

Defects of the port itself, which Lucene does not have:

* **Merge selection:** `LogMergePolicy` skipped segments that were already
  merging, joined segments that are not adjacent, and returned no specification
  when it expunged deletes. #782 (`23893746`).
* **Regular expressions and dates** match `java.util.regex` over UTF-16 units and
  `SimpleDateFormat` in zone names and week dates (`cdd6cb7c`,
  `fcb39038`, `0b964849`).
* **Order of field attributes** in `.fnm`: the attributes that a doc-values
  generation writes follow the order of a Java `HashMap`, as Lucene's do. #783
  (`5cba7b3d`).
* **Doc-values generations** of `IndexWriter::try_update_doc_value` with several
  fields: they were numbered in a random order; they follow Lucene's now. #783
  (`5cba7b3d`).
* **Stored fields** are decompressed slice by slice, and decoding stops when the
  visitor stops. #741 (`48a40b3b`).
* **`CheckIndex`** printed each I/O error twice. #707 (`6c301c98`).
* **Floating-point text** of subnormal values follows Java. #779 (`68c00c85`).
* **`SearcherManager` and `ReferenceManager`** stopped refreshing after a panic
  in a refresh: every later `maybe_refresh` returned `false`, as if another
  thread were refreshing. They refresh again. A failure to release the old
  reference, and a failure of a listener after a failed refresh, were dropped;
  the caller now receives them (`01ef65b2`).
* **Several damaged segments:** a reader opens its segments from the last to the
  first, as Lucene does, so it reports the damage of the last one, not of the
  first (`01ef65b2`).
* **Closing a reader** dropped every failure after the first; the later ones are
  now suppressed exceptions of the first (`01ef65b2`).
* **I/O errors that are reported twice** keep their Java class, file names,
  suppressed exceptions and cause, instead of the message only (`01ef65b2`).
* **`FileDeleter`** holds no lock while it calls the directory or the messenger,
  so both can call it back (`01ef65b2`).
* **Order of the commit user data:** a copy of a `SegmentInfos`, and
  `IndexWriter::get_live_commit_data` of a writer opened on a commit, list the
  entries in the order of a new Java `HashMap`, as Lucene's do. With more than
  one entry the order in `segments_N` could differ from Lucene's; the values
  were right. #800 (`e91525a3`).
* **A refresh inside a refresh:** a `RefreshListener` that called
  `maybe_refresh_blocking` on the refreshing thread waited for itself forever,
  and `maybe_refresh` returned `false` there. The refresh lock of
  `ReferenceManager`, so of `SearcherManager` and `ReaderManager` too, is
  reentrant now, as Lucene's is
  (`tests/reader_close_and_nested_refresh.rs`). #803.
* **`IndexReader::dec_ref`** dropped the failure of the closed listeners when
  `do_close` failed too; it is now a suppressed exception of the first. A panic in
  `do_close` skipped the listeners and left the parent readers open; both are told
  now (`tests/reader_close_and_nested_refresh.rs`). #804.

### Declared divergences

Divergences between the port and Lucene are declared in the documentation of the
item concerned. In sprint 23 the number of declarations in `src` and
`crates/*/src` went from 1,096 to 1,024, with two new ones:

* A corrupt `segments_N` with an absurd overlay count fails with an end-of-file
  error; Java fails with `OutOfMemoryError`, because it allocates the array
  before it reads it (`src/index/segment_infos.rs`).
* The merge copies of the stored-fields reader share a small object with what
  they need from the original reader; Java's copies hold the reader itself
  (`src/codecs/lucene90/stored_fields.rs`).

Sprint 24 declares two in `rucene`, and those of `rucene-replicator`, which
[its specification](specs/modules/replicator.md#5-declared-divergences) lists:

* The `ClassCastException` of `StandardDirectoryReader::open_with_segment_infos`
  takes the class name from the reader's `toString()`
  (`src/index/directory_reader.rs`).
* Outside Unix, `util::nano_time` counts from the first call in the process, so
  the values of two processes cannot be compared (`src/util.rs`).

It removes the one of `StandardDirectoryReader`, whose close dropped the
suppressed failures.

### Migration from Lucene 10.5 to Lucene 10.6

This ports the sections of Lucene's
[`MIGRATE.md`](https://github.com/apache/lucene/blob/releases/lucene/10.6.1/lucene/MIGRATE.md)
that concern the ported modules.

#### Thai analysis produces different terms

An index built with Rucene 0.3.0 may stop matching Thai queries until it is
reindexed. Three defaults change:

* **`ThaiAnalyzer`** applies `ThaiCharFilter` to the input, and
  `ThaiNormalizationFilter` and `ThaiRepeatFilter` between `DecimalDigitFilter`
  and the stop filter. Its normalization applies the char filter and
  `ThaiNormalizationFilter` too. Text with decomposed Sara Am (`น` + `ํ` + `้` +
  `า`), doubled Sara E (`เเ`), repeated or misordered vowel and tone marks,
  zero-width characters, or the repetition mark `ๆ` is analyzed differently.
* **`ThaiAnalyzer::get_default_stop_set`** returns 87 entries instead of 115: 30
  common content words (for example `ผล`, `เปิด`, `ส่ง`, `ทาง`) are gone, and
  `ทำให้` and `สำหรับ` are new. Words that used to be dropped are now indexed.
* **`ThaiTokenizer`** also cuts at white space when its 1,024-unit buffer fills.
  Only text without a sentence break for 1,024 or more units is affected.

| Input | Before | Now |
|---|---|---|
| `น` `ํ` `้` `า` + `ตาลทราย` | `นํ้าตาลทราย` | `น้ำตาล`, `ทราย` |
| `เเมวนอนหลับ` | `เเมวน`, `อ`, `น`, `หลับ` | `แมว`, `นอน`, `หลับ` |
| `ผลไม้และการเปิดตัวสินค้า` | `ผลไม้`, `ตัว`, `สินค้า` | `ผลไม้`, `เปิด`, `ตัว`, `สินค้า` |
| `สวัสดีๆ` | `สวัสดี`, `ๆ` | `สวัสดี`, `สวัสดี` |

To keep the previous output, for example to search an existing index without
reindexing, build the analyzer from the previous components. `legacy_stop_set` is
the [`stopwords.txt`](https://github.com/FlavioCFOliveira/Rucene/blob/v0.3.0/crates/rucene-analysis-common/resources/org/apache/lucene/analysis/th/stopwords.txt)
of release 0.3.0:

```rust
use std::sync::Arc;

use rucene::analysis::{
    new_lower_case_filter, new_stop_filter, Analyzer, AnalyzerState, CharArraySet, CharReader,
    GlobalReuseStrategy, SharedTokenStream, TokenStream, TokenStreamComponents,
};
use rucene::error::Result;
use rucene::util::atomic_ref_cell::AtomicRefCell;
use rucene_analysis_common::analysis::core::decimal_digit_filter::new_decimal_digit_filter;
use rucene_analysis_common::analysis::th::thai_tokenizer::new_thai_tokenizer;

#[derive(Debug)]
struct LegacyThaiAnalyzer {
    state: AnalyzerState,
    stopwords: CharArraySet, // the stopwords.txt shipped with Lucene 10.5
}

impl LegacyThaiAnalyzer {
    fn new(legacy_stop_set: CharArraySet) -> Self {
        Self {
            state: AnalyzerState::new(Box::new(GlobalReuseStrategy)),
            stopwords: legacy_stop_set,
        }
    }
}

impl Analyzer for LegacyThaiAnalyzer {
    fn analyzer_state(&self) -> &AnalyzerState {
        &self.state
    }

    fn java_class_name(&self) -> &'static str {
        "LegacyThaiAnalyzer"
    }

    fn create_components(&self, _field_name: Option<&str>) -> Result<TokenStreamComponents> {
        let source = Arc::new(AtomicRefCell::new(new_thai_tokenizer()?));
        let tokenizer = Arc::clone(&source);
        let set_reader = Box::new(move |reader: Box<dyn CharReader>| {
            tokenizer.borrow_mut().set_reader(reader)
        });
        let result = new_lower_case_filter(Box::new(SharedTokenStream::new(source)))?;
        let result = new_decimal_digit_filter(Box::new(result))?;
        let result = new_stop_filter(Box::new(result), self.stopwords.clone())?;
        Ok(TokenStreamComponents::new(
            set_reader,
            Arc::new(AtomicRefCell::new(result)),
        ))
    }

    fn normalize_token_stream(
        &self,
        _field_name: Option<&str>,
        input: Box<dyn TokenStream>,
    ) -> Box<dyn TokenStream> {
        let result = new_lower_case_filter(input).expect("the input has a CharTermAttribute");
        let result = new_decimal_digit_filter(Box::new(result));
        Box::new(result.expect("the input has a CharTermAttribute"))
    }
}
```

This keeps the cut points of the new tokenizer. Lucene restores the previous ones
with a subclass of `ThaiTokenizer` that overrides `isSafeEnd`; in Rucene that
needs a `SegmentingTokenizerBaseLogic` of your own, whose default `is_safe_end`
accepts only the five line and paragraph separators.

#### Vector similarity queries name their kind

Lucene 10.5.0 changed the meaning of the two numbers of these constructors, from
(traversal similarity, result similarity) to (result similarity, decay), without
a compile error. Both behaviours now have a name, for `Float` and `Byte` alike:

| Behaviour | Type | Constructor with two numbers |
|---|---|---|
| Lucene 10.5 and Rucene 0.3.0: the walk through the graph adapts, with a decay factor in `[0, 1]` | `FloatVectorSimilarityQueryAdaptive` | `with_decay(field, target, result_similarity, decay, filter)` |
| Lucene 10.4: a fixed threshold for walking the graph. Deprecated in Lucene | `FloatVectorSimilarityQueryExplicit` | `with_traversal_similarity(field, target, traversal_similarity, result_similarity)` |

**Migration:** replace `FloatVectorSimilarityQuery::` with
`FloatVectorSimilarityQueryAdaptive::`, and `ByteVectorSimilarityQuery::` with
`ByteVectorSimilarityQueryAdaptive::`. The constructors `new`, `with_filter`,
`with_decay` and `with_strategy` keep their names and arguments, and the results
do not change.

### Changed — tests and tools

* **Replication tests** (`crates/rucene-replicator/tests`): the 3 test classes of
  `lucene/replicator` (15 methods); an oracle that compares values, messages and
  exceptions with Lucene 10.6.1; replication between Lucene and Rucene in both
  directions, with a byte-by-byte comparison of the index files; and replication
  between separate machines. #794–#799, #802 (`3fe51983`, `5a072611`,
  `c0255f01`, `6213b59a`). The nightly suites pass with three seeds each.
* **`tools/census/sprint17_tests.py`** also counts the `replicator` module; run it
  with `--lucene /tmp/lucene1061/lucene`. #801.
* **The Java oracles run on Lucene 10.6.1** and randomizedtesting 2.9.2.
  `tests/jvm_fixture/mod.rs` defines both versions, so a test can also ask for
  Lucene 10.5.0. The recorded fixtures were made again with 10.6.1. #693, #782
  (`49b4ab62`, `f6c2fccb`).
* **`randomizedtesting`** ports release 2.9.2. #695 (`49b4ab62`).
* **The generators** in `tools/gen` and `tools/translate` read the clone of Lucene
  10.6.1 (`/tmp/lucene1061`) by default. #785.
* **Documentation:** the specifications, `CLAUDE.md`, `README.md` and the crate
  documentation name Lucene 10.6.1. Citations of source lines in items that did
  not change still refer to 10.5.0; see
  [`specs/workflow.md`](specs/workflow.md#21-lucene-version-of-a-source-citation).
  #785.

## [0.3.0] - 2026-12-01

Third release. It covers the 28 commits of `develop` from `v0.2.0` to
`5df28574`: sprints 21 ("Benchmark-driven optimisation", tasks #686–#690) and
22 ("Performance optimization", task #691) of the `rucene` roadmap, and the
merge of `main` (release 0.2.0) into `develop` (`9ae98ab3`), plus the
release fixes on `release/0.3.0` (`2479b706`, `44a03b89`, `78d6fb4b`). Each of the 25
non-merge commits names the `rmp` task it serves. The release adds no
dependency, no cargo feature and no workspace crate, and no commit or task
records a change to an index file format.

Release notes: [`docs/releases/0.3.0.md`](docs/releases/0.3.0.md).

**Breaking changes.** The public API of `rucene` changed incompatibly, mainly
because the term buffer now holds UTF-16 code units; see
[Changed — breaking changes to the public API](#changed--breaking-changes-to-the-public-api).
The crate is pre-1.0, so the minor version is bumped. The API changes were
found by comparing the rustdoc JSON (nightly `--output-format json`) of
`v0.2.0` and `develop` for every crate whose sources changed; items marked
`#[doc(hidden)]` are not part of that comparison.

**Coverage figures.** The KG coverage and divergence figures were not
re-measured for this release.

### Added

* **`tools/bench-compare`: the dataset-dependent algorithms.** New commands
  `layout`, `enwiki-bz2`, `reuters-lines` and `input-index` place Lucene's
  external datasets (enwiki-20070527, `enwiki.random.lines.txt`, geonames
  2013, top-100k words) where the `.alg` files read them; per-algorithm path
  overrides run on a copy of the `.alg`; Lucene runs lift the JDK 25 JAXP
  entity limits that stop its enwiki reader after 1,079 documents; the size,
  line count and SHA-256 of an output line file are recorded. 9 of the 14
  dataset algorithms now have a Lucene reference. #688 (`4402b6d6`;
  `tools/bench-compare/README.md`).
* **`CharTermAttribute::term_string`**, a provided method, Java's
  `toString()` on the UTF-16 buffer. #686 (`076975be`).
* **`rucene::search::phrase_matcher::PhrasePostings` and
  `PhraseConjunction`**, which own the postings of a phrase (see
  [Changed — performance](#changed--performance)). #689 (`9c167505`).
* **`SimScorerSource::into_shared`**. #689 (`55ecebfa`).
* **Tests** (unit tests in the changed modules):
  `char_term_counts_utf16_units_like_java`,
  `char_term_keeps_lone_surrogates_like_java`,
  `char_term_copy_bytes_ref_to_matches_get_bytes_ref`
  (`src/analysis/tokenattributes.rs`); `utf8_to_utf16_matches_encode_utf16`
  (`src/analysis/reusable_string_reader.rs`);
  `field_position_hints_resolve_every_order_to_the_named_per_field`
  (`src/index/indexing_chain.rs`); `lz4_sequence_fast_path_matches_the_java_path`
  (`src/util/compress.rs`); `read_v_int_and_v_long_match_the_input_at_every_cut`,
  `read_group_vints_matches_lucene_fall_through_path`,
  `branch_less_group_decodes_each_width` (`src/codecs/compressing.rs`);
  `mapped_reads_match_heap_reads` (`src/codecs/lucene104/postings_reader.rs`);
  `point_tree_cells_equal_cells_read_from_prefixes` (`rucene-spatial-extras`);
  five in `rucene-benchmark` (`jdk/sax.rs`, `jdk.rs`, `line_doc_source.rs`);
  `TestLengthFilter.testCountsUtf16Units` (`rucene-analysis-common`).
  #686, #687, #689, #691.

### Changed — breaking changes to the public API

Pre-1.0: allowed in a minor release, declared here. No item was renamed
without a replacement; the removed items were port-only conversions that the
UTF-16 buffer makes unnecessary.

**`rucene`**

* **`CharTermAttribute` holds UTF-16 code units, as Java's `char[]`**:
  `copy_buffer`, `buffer`, `buffer_mut` and `resize_buffer` take or return
  `[u16]` instead of `[char]`; `char_at` returns `u16`; `append_char` takes
  `u16`. Lengths and indices count UTF-16 units. **Migration:** pass and read
  UTF-16 units (`str::encode_utf16`, `char::encode_utf16`); use
  `term_string()` for the term as a `String`. #686 (`076975be`).
* Following the same change: `character_utils::to_lower_case` and
  `to_upper_case`, `ArrayUtil::parse_int`, `parse_int_radix` and `hash_code`,
  and `CharacterRunAutomaton::run_chars` take `[u16]` instead of `[char]`.
  **Removed:** `character_utils::term_to_utf16`, `set_term_utf16`,
  `to_lower_case_utf16` and `to_upper_case_utf16` (and their re-exports in
  `rucene::analysis`), and `BytesRefBuilder::copy_char_array`. **Migration:**
  call `to_lower_case` / `to_upper_case` on the UTF-16 buffer; the other
  removed functions converted to or from the old `char` buffer and have no
  use now. #686 (`076975be`).
* **`PhrasePositions`**: the public field `postings` is an index (`usize`)
  into the postings a `PhraseConjunction` owns, instead of a
  `SharedPostings`; `new` takes that index, and `first_position` and
  `next_position` take `&mut PhrasePostings`. `PhraseImpactsDISI` is
  `ImpactsDISI<PhraseConjunction>`. #689 (`9c167505`).
* **`SlowImpactsEnum<P: ?Sized + PostingsEnum = dyn PostingsEnum>`** is
  generic over its delegate; the default keeps the old type. #689
  (`15564a27`).
* **`MaxScoreCache::advance_shallow`, `get_max_score`,
  `get_max_score_for_level_zero` and `get_skip_up_to`** take
  `&mut S` for `S: ImpactsSource + ?Sized` instead of
  `&mut dyn ImpactsSource`. Calls compile unchanged; a function-pointer use
  needs the type parameter. #691 (`34c7e676`).
* **`postings_reader::read_v_int15` and `read_v_long15`** are generic over
  `I: DataInput + ?Sized` instead of taking `&mut dyn DataInput`. Calls
  compile unchanged. #691 (`9c11d2d6`).

**Other workspace crates** (`publish = false`; listed for users who depend on
them through git)

* `rucene-analysis-common` and `rucene-queryparser`: `jdk::character::chars_to_utf16`,
  `to_term_char`, `utf16_length` and `utf16_to_term_chars` removed;
  `rucene-analysis-common` adds `code_point_count`, `to_chars_into` and
  `RuleBasedCollator::get_collation_key_units`. `fold_to_ascii`,
  `ASCIIFoldingFilterLogic::fold_to_ascii_term`,
  `ScandinavianNormalizer::process_token` and `StemmerOverrideMap::get` take
  `[u16]`; `CollationKey::get_source_string` returns `String` instead of
  `&str`. #686 (`076975be`).
* `rucene-benchmark`: `jdk::sax::SaxParser::parse` reads bytes
  (`&mut dyn Read`) and `DefaultHandler::characters` receives `&str`
  (`bcc49775`); `TaskStatsRef` is a struct with `lock()` returning a
  `TaskStatsGuard`, instead of a type alias (`18b92467`); new
  `jdk::ThreadIdHasher` (`bcc49775`). #689.
* `rucene-facet`: new `taxonomy::lru_hash_map::JavaHashCodeHasher`. #689
  (`686c327a`).
* `spatial4j`: `SpatialContext::get_shape_factory` returns `&Arc<dyn ShapeFactory>`
  (`6c5a4846`); `Circle::reset` takes `&mut self` (`ae73425c`); new
  `SpatialContext::dist_calc`, `SpatialContextRef::with`,
  `BaseShape::is_geo`, `BaseShape::with_ctx` and
  `CircleState::enclosing_box_ref`. #689.
* `rucene-spatial-extras`: the cell API of `prefix::tree` and of the visiting
  prefix-tree queries changed: `CellRef` is `Box<dyn Cell>`;
  `CellIterator::next`, `next_from` and `this_cell` lend `&dyn Cell`;
  `CellIteratorBase` and the public fields of `LegacyCellState` are removed
  (accessors replace the fields); `VisitorHooks` and `FacetVisitor::visit`
  take the new `VNodeRef`; new `AsCell`, `CellBytes` and `CellShape`. #689
  (`2a37b434`, `ae73425c`, `ca62ec21`, `26501da2`).

Hidden trait methods with default bodies were added to `IndexableField`
(`concrete_field_type`), `LeafCollector` (`collect_single_scorer_window`) and
`DocIdSetIterator` (`disi_as_any_mut`, `disi_into_any`). Implementors need no
change. #689 (`076975be`, `ae73425c`).

### Changed — behaviour made faithful to Lucene

* **Term text is UTF-16, as in Java.** A supplementary character counts as
  two units in a term's length (for example in `LengthFilter`), `charAt` and
  `subSequence` index UTF-16 units, and a lone surrogate is kept in the
  buffer and encoded as `EF BF BD` in UTF-8, as `UnicodeUtil.UTF16toUTF8`
  does. The tokenizers, scanners and filters of `rucene`,
  `rucene-analysis-common`, `rucene-analysis-icu`, `rucene-queryparser` and
  the other crates that use the buffer are rewritten to Java's buffer form; this removes the `char`-buffer
  divergences declared on them in 0.2.0. Remaining declared divergence: the
  Rust `String` results (`term_string`, `sub_sequence`) show a lone surrogate
  as U+FFFD. #686 (`076975be`; tests listed under [Added](#added)).
* **Group-varint decoding** takes Lucene's branch-less path for
  memory-mapped inputs again; the declared divergence (always the
  fall-through path) is now limited to callers that hold only a
  `&mut dyn DataInput`. Both paths decode the same bytes to the same values.
  #691 (`9c11d2d6`; `src/util.rs`).

### Changed — performance

Sprint 21 compared Rucene with Lucene 10.5.0 on Lucene's `byTask` algorithms
(`tools/bench-compare`) and removed observed root causes over 15 rounds
(#687, #689); sprint 22 ran six gain-per-cost rounds on the `rucene` crate
(#691). Every change keeps Lucene's behaviour, random draws and file
formats; new internal deviations are declared in the code (see below).

* **Result** (ratio R/L of Rucene to Lucene wall time; below 1.0 Rucene is
  faster): at `f22e657a`, against the stored Lucene 10.5.0 references,
  **all 28 algorithms with a comparable total are below 1.0; total wall
  R/L 0.733, geometric mean 0.704** (sprint 22 `PROGRESS` and #691
  `DECISION` of 2026-12-01; recomputed from the recorded table for these
  notes). At 0.2.0, 17 of 20 algorithms were below 1.0. The figures were not
  re-measured at `9c11d2d6` (round 6, the last perf commit), which was judged
  on instruction counts only (−0.2 % to −2.1 % on five algorithms, unchanged
  on `sloppy-phrase`, +0.2 % to +0.5 % on `sort-standard` and `collector`;
  wall time within noise; #691 `PROGRESS` of 2026-12-01).
  Method and per-algorithm values: [release notes](docs/releases/0.3.0.md#performance-compared-with-lucene).
* **Correction to 0.2.0.** The 0.2.0 figures predated the release fix
  `0306398d`; round 1 of sprint 21 measured that this fix had raised
  `sort-standard` `SearchWithSort` from 1.02 to 1.88 (per-document dynamic
  `next_doc` and `collect`). The window hook of `076975be` (below) removes
  that cost without changing the collection order. #687, #689.
* **Indexing:** per-field position hint in `IndexingChain`; in-place UTF-8
  term copy (`04024043`, #687); concrete field type read once per field
  (`076975be`); analyzer, info stream and similarity read once per chain
  (`2a37b434`); field loop and flush postings walk without adapters
  (`9c167505`); per-token analysis, postings push, `invert` helpers and
  `ByteBuffersDataOutput` v-int writes inlined (`34c7e676`, `f22e657a`, #691);
  `ReusableStringReader` decodes UTF-8 to UTF-16 with an ASCII fast path
  (`7cb76352`).
* **Search:** the `BooleanScorer` single-scorer window runs a static
  `collect` loop per collector type, with the `TermScorer` iterator hoisted
  as `BooleanScorer.java:281-289` does (`076975be`, `2a37b434`);
  `TermScorer` holds its postings, impacts and norms by concrete type
  (`15564a27`, `55ecebfa`, `22cfece9`, `ae73425c`); the block-max
  conjunction loop runs over concrete `TermScorer`s (`22cfece9`); BM25 bulk
  scorer pass-through (`686c327a`); `DisjunctionScorer` reuses one buffer
  (`55ecebfa`); `MaxScoreCache` dispatches statically (`34c7e676`); phrase
  postings are owned by `PhraseConjunction`, with no `Rc<RefCell>` borrow per
  position step (`9c167505`); `SloppyPhraseMatcher::advance_pp` inlined
  (`7cb76352`).
* **Codecs and store:** block-tree suffixes and postings tails, skip
  entries and stored-field v-ints read from the mapped input (`2a37b434`,
  `9c11d2d6`); dense norms read the mapped bytes (`f22e657a`); norms
  instance caches for merging (`7cb76352`); LZ4 decodes whole sequences from
  the mapped input, with wide literal and match copies and the same output
  bytes (`18b92467`, `6c5a4846`, `55ecebfa`).
* **Merging:** merge postings owned by their subs and reset in place, passed
  by concrete type, and the merge sub step inlined (`15564a27`, `18b92467`,
  `6c5a4846`, `7cb76352`, `9a86a41c`).
* **Modules:** `rucene-facet` label cache is an access-ordered map as Java's
  `LinkedHashMap(accessOrder=true)` (`686c327a`); `spatial4j` and
  `rucene-spatial-extras` cells and shapes without per-read locks or clones,
  and by-value rectangles for the default shape factory (`bcc49775`,
  `2a37b434`, `6c5a4846`, `ae73425c`, `ca62ec21`, `26501da2`);
  `rucene-queryparser` `SimpleDateFormat` computes its text coder once per
  parse and caches the Latin-1 status of its names, and the JDK collation
  key of `rucene-analysis-common` is built from the term's UTF-16 units
  (`076975be`, `bcc49775`).
* **`rucene-benchmark` harness** (#689): the enwiki and line-file readers
  decode UTF-8 once (`bcc49775`); per-thread allocation counters
  (`15564a27`); pooled task statistics (`18b92467`); `DocMaker` settings
  read as plain copies (`702ec4ee`). mimalloc was added to the benchmark
  binary (`26501da2`) and removed by user decision (`d3627216`); the release
  has no allocator change.
* **New internal deviations, declared in the code** (no observable
  difference, user-approved where noted): the hidden hooks above (P1 and P2,
  user decisions of 2026-11-29; the norms hook, user-approved), the
  mapped-input reads of norms, postings and group varints, the
  `ReusableStringReader` UTF-8 decoder, and the by-value rectangle of the
  default shape factory, whose `getBoundingBox` returns an equal copy
  (`spatial4j/src/shape/shape_factory.rs`).

### Changed — tests

* The `DemoHTMLParser` oracle corpus (49 files) is in the repository,
  `crates/rucene-benchmark/tests/fixtures/html/`, stored byte for byte
  (`-text`); `benchmark_spellout_oracle` gets Lucene's values at test time
  from a new `spell` scenario of `tests/fixtures/sprint17-oracle/BenchmarkOracle.java`.
  No test reads fixtures from `.rucene-test-tmp` any more. #690 (`589ec175`,
  `145d07bf`, `08abc297`).
* Release fix: `test_doc_values_suite_draws_match_lucene`
  (`rucene-test-framework`) failed one row under load at `5df28574`. Lucene's
  own draws on that row depend on whether a background
  `ConcurrentMergeScheduler` merge finishes before `getReader()`; with the same
  merge delay injected, Java and Rust draw the same value. The Java oracle
  `BaseFormatSuitesOracle` now runs a shadow `ConcurrentMergeScheduler` with a
  system-property merge delay, sweeps 0–500 ms, and records Lucene's other
  values as `alt` rows of `base_doc_values_draws.tsv`; the Rust test accepts
  only recorded values, and rows without alternatives stay exact (`2479b706`).

### Fixed — documentation (release fixes)

* The five rustdoc warnings added since 0.2.0 (links to private items and a
  redundant link target in `src/util.rs`, `rucene-spatial-extras`
  `legacy_cell.rs`, `rucene-benchmark` `stats/points.rs` and `jdk.rs`) are
  fixed; `cargo doc --workspace --no-deps` reports 88 warnings, as at 0.2.0
  (`44a03b89`).
* The doc comment of `PackedQuadPrefixTree::read_cell` no longer describes the
  fallback that `ca62ec21` removed (`78d6fb4b`).

### Known limitations

Changes since 0.2.0 only; the rest of the
[0.2.0 list](#known-limitations-1) is not repeated and was not re-verified
unless stated.

* **No longer applies:** the three algorithms slower than Lucene in 0.2.0
  (`collector`, `sort-standard`, `sloppy-phrase`) are below 1.0 at
  `f22e657a` (0.952, 0.951 and 0.938). Per-operation ratios were not
  re-tabulated at that commit.
* **No longer applies:** the UTF-16 term buffer (#686) and the
  `Rc<RefCell>` shared postings in phrase matching (`9c167505`).
* **New:** the `basicNRT` search rate is about 6 % below Lucene's, and was
  bimodal across runs (#691, 2026-12-01; not traced).
* **New:** three optimisations await a user decision because each needs a
  new public API, a new trait hook or a new divergence: F22-5-4
  (`MergeState` field), F22-5-9 (`PhraseMatcher` hook), F22-5-8 (batched
  rate-limited writes). #691.
* **New:** some filters still copy the term into a scratch `Vec<u16>` and
  back instead of editing in place (Turkish, Irish and Greek lower case,
  Serbian, German normalization, and others; #686 log).
* **Benchmark comparison:** `facets` and `tokenize` never end in Lucene
  (`ReutersContentSource` ignores `content.source.forever`); `highlighters-*`
  and `readContentSource` fail in Lucene 10.5.0 itself, and Rucene reproduces
  each failure; `micro-standard` has no Lucene total. #688, #689.
* **Not re-checked for 0.3.0:** the `collector` memory growth, the
  store-slice allocations per query and `IndexFileDeleter::check` on the
  merge thread.

## [0.2.0] - 2026-11-27

Second release. It covers the 97 commits of `develop` from `v0.1.0` to
`070015e6` (sprints 17, 18, 19 and 20 of the `rucene` roadmap; every
non-merge commit names the `rmp` task it serves) and the release fixes on
`release/0.2.0` (`0306398d`).

Release notes: [`docs/releases/0.2.0.md`](docs/releases/0.2.0.md).

**Breaking changes.** The public API of `rucene` changed incompatibly; see
[Changed — breaking changes to the `rucene` API](#changed--breaking-changes-to-the-rucene-api).
The crate is pre-1.0, so the minor version is bumped.

**Coverage figures.** The KG coverage and divergence figures of 0.1.0 were not
re-measured for this release.

### Added — ported Lucene modules

Each crate ports one Lucene 10.5.0 module (sprint 17). Evidence: the crate's
`tests/` directory, including its Java-oracle tests, and the `rmp` tasks.

* **`rucene-memory`** (`lucene/memory`, `MemoryIndex`): #612, #629
  (`d58abe96`, `4aaea6c9`, `c995a5b2`). Oracle: `memory_index_oracle.rs`.
* **`rucene-facet`** (`lucene/facet`: root, `sortedset`, `taxonomy`, `range`,
  `rangeonrange`, `facetset`): #613–#615, #630 (`d58abe96`, `4aaea6c9`,
  `568d2e58`, `cfa4ca49`, `01e8f4a9`). Oracle: `facet_oracle.rs`.
* **`rucene-highlighter`** (`lucene/highlighter`: `highlight`,
  `vectorhighlight`, `uhighlight`, `matchhighlight`): #616, #617, #629
  (`d58abe96`, `568d2e58`, `4f999b12`, `dcb4d959`, `648ac89a`). Oracle:
  `highlighter_fragments_oracle.rs`.
* **`rucene-spatial3d`** (`lucene/spatial3d`): #618–#620, #631 (`3f097814`,
  `c995a5b2`). Oracle: `spatial3d_oracle.rs`.
* **`rucene-spatial-extras`** (`lucene/spatial-extras`, `prefix` and
  `prefix.tree` included): #623, #624, #632 (`3f097814`, `12d3ca60`,
  `eaf78583`). Oracle: `spatial_extras_oracle.rs`.
* **`rucene-spatial-test-fixtures`** (`lucene/spatial-test-fixtures`): #631
  (`0b6f3838`).
* **`rucene-benchmark`** (`lucene/benchmark`: `byTask`, `quality`, `trec`,
  `utils`): #625–#627, #633 (`12d3ca60`, `f685660a`, `2cf6b192`, `cfa4ca49`).
  Lucene's 37 `conf/*.alg` files are copied unchanged into `tests/conf/`.
  Executables for the five main classes (`benchmark`, `query_driver`,
  `quality_queries_finder`, `extract_wikipedia`, `sample`): #639 (`be24f481`).
  Oracle: `benchmark_oracle.rs`.
* **`rucene-analysis-icu`** (`lucene/analysis/icu`, with the build tools
  `rbbi_rule_compiler` and `generate_utr30_data_files`): #641, #642
  (`df1d7dee`, `7c66c9cb`, `8f6e8648`, `1394d707`). Oracle: `icu_oracle.rs`.

### Added — ported third-party libraries

Each is limited to the part the ported Lucene modules use, and each translated
file keeps its upstream copyright and licence notice (`NOTICE`).

* **`icu4j`**: ICU4J 77.1, the classes `lucene/analysis/icu` reaches, whole
  files, with the 3476 ICU data files they load embedded unchanged: #640,
  #643–#656 (`37433a99`, `77fe5e56`, `4750c3f1`, `6a1980ea`, `d693be32`,
  `df8a62a8`, `49214b11`, `aebd5f6e`).
* **`spatial4j`**: spatial4j 0.8: #621 (`3f097814`).
* **`s2-geometry`**: s2-geometry-library-java 1.0.0: #622 (`3f097814`).
* **`nekohtml`**: NekoHTML 1.9.17, with the Xerces-J 2.12.2 and SAX 2.0.2
  types it needs: #635 (`4aaea6c9`).

### Added — `rucene`

* `impl TwoPhaseCommit for IndexWriter` (`IndexWriter.java:198`): #659
  (`412b9ff2`).
* `HasIndexSlice` on the off-heap float, byte and scalar-quantized vector
  values; the memory-segment flat scorer routes through it as Lucene does:
  #660 (`412b9ff2`).
* `MergedTermsEnum`, returned by the merged sorted and sorted-set doc values:
  #662 (`e6a0bf9b`).
* Members the KG reported missing outside the sprint-17 modules: #634, #647
  (`2df9511a`, `cc7df513`).

### Added — tooling and licensing

* **`tools/bench-compare`**: runs one `byTask` algorithm on Reuters-21578 with
  Lucene 10.5.0 and Rucene and prints both reports side by side, with medians
  over several runs: #673, #677 (`ce1d6a95`, `35aef0ca`).
* **`tools/kgsync`** (Rust) replaces the `tools/kg` Python chain for the
  Knowledge Graph. Each layer derives the desired state of the slices it owns
  (the `syn` AST of the crate, the javac AST of every reference module, the
  port claims in the doc comments, `git` and `rmp`). It reads the current state
  concurrently with the parse, writes only the difference, and skips a layer
  whose inputs are unchanged. Measured on 16 cores: 0.15 s with no change,
  about 1.8 s for a commit that changes Rust sources, 4–7 s for a full
  verification. Every identity now carries a `UNIQUE` constraint, and Rust
  types are keyed by `qualifiedName` (#658, `4ff33119`;
  `tools/kgsync/README.md`, `knowledge-model.md`).
* **`licenses/Apache-2.0.txt`**, and `NOTICE` entries for ICU4J 77.1,
  spatial4j 0.8, s2-geometry-library-java 1.0.0, NekoHTML 1.9.17, Apache
  Xerces-J 2.12.2, SAX 2.0.2, and the ICU data and Unicode-derived files of
  `lucene/analysis/icu`.

### Changed — breaking changes to the `rucene` API

* **Minimum supported Rust version 1.100** (was 1.89) in every manifest, by
  user decision. The technical minimum is 1.95.0, the first release where the
  code compiles: it uses `if let` guards on match arms, stable since Rust
  1.95.0 (rust-lang/rust `RELEASES.md`, PR #141295); `f4a54f53` introduced
  them. 1.100 is a policy choice above that minimum: every release gate ran on
  rustc 1.100.0 (2026-11-09). **Migration:** build with Rust 1.100 or later.
* **`LuceneError` is one pointer wide**: `pub struct LuceneError(Box<LuceneErrorInner>)`,
  which dereferences to `LuceneErrorInner` (`kind`, `suppressed`, …). A struct
  pattern `LuceneError { kind: …, .. }` no longer compiles. **Migration:**
  match on `error.kind` (`matches!(error.kind, LuceneErrorKind::…)`),
  `error.kind()` or `error.into_kind()`. #675, #676 (`f4a54f53`).
* **`SortedDocValues` and `SortedSetDocValues`**: `terms_enum` and
  `intersect` take `&mut self` instead of `self: Box<Self>` and return
  `Box<dyn TermsEnum + '_>`, which borrows the values, as Lucene calls
  `termsEnum()` on the same object more than once; both traits now require
  `Send`. **Migration:** implementors change the two signatures and make the
  type `Send`; callers keep the values alive while the terms enum is in use.
  #662, #668 (`e6a0bf9b`, `f7151f46`).
* **`SortedDocValuesTermsEnum` and `SortedSetDocValuesTermsEnum`** take a type
  parameter `P: DocValuesRef` (new trait, implemented for `&mut V`, `Box<V>`
  and `Arc<Mutex<Box<V>>>`) instead of the values type `V`. `new(Box<V>)` still
  compiles; a type written as `SortedDocValuesTermsEnum<dyn SortedDocValues>`
  does not. #668 (`f7151f46`).
* **`FilteredTermsEnum`, `TermsEnumIndex` and `AutomatonTermsEnum::new`** carry
  the lifetime of the terms enum they wrap (`FilteredTermsEnum<'a>`,
  `TermsEnumIndex<'a>`). **Migration:** add the lifetime, `'static` for an
  owned terms enum. #662 (`e6a0bf9b`).
* **`HnswUtil::graph_is_rooted(reader, vector_field)`** drops its third
  parameter: it unwraps `FilterLeafReader` and casts to `CodecReader` itself,
  as `HnswUtil.java:208-215` does. #664 (`412b9ff2`).
* **`DocIdSetBuilder::build`** returns `Box<dyn DocIdSet + Send + Sync>`
  (`d58abe96`, #612–#617).
* **LZ4 `compress` and `compress_with_dictionary`** are generic over the
  output and the hash table (`O: DataOutput + ?Sized`, `H: Lz4HashTable + ?Sized`)
  instead of taking `&mut dyn` arguments. Calls compile unchanged; use as a
  function pointer needs the type parameters. #679 (`7e5a6923`).
* `search::bayesian_score_estimator::JavaRandom` moved to
  `util::java_random::JavaRandom`; the old path re-exports it (`d58abe96`).

### Changed — behaviour made faithful to Lucene

* `HnswUtil.graphIsRooted` unwrapping, see above: #664 (`412b9ff2`).
* The three geo doc-values queries build a `TwoPhaseIterator` in a
  `ConstantScoreScorer` with Lucene's match costs, and `isCacheable` uses
  `DocValues.isCacheable(ctx, field)`: #665 (`412b9ff2`).
* `LatLonPointDistanceQuery`, `XYPointInGeometryQuery` and every
  `SpatialQuery`-based query intersect only in `ScorerSupplier.get`, with the
  cost estimated once (`SpatialQuery.java:150-391`): #666 (`412b9ff2`).
* `SortedSetSelector.wrap` returns the unwrapped singleton first
  (`SortedSetSelector.java:70-75`): #667 (`412b9ff2`).
* `TermOrdValComparator` and `DocValuesRewriteMethod` share one values object
  with its terms enum, as Java does: #668 (`f7151f46`).
* The benchmark puts `analysis-icu` on the analysis SPI class path, as
  Lucene's benchmark runtime class path does: #661 (`412b9ff2`).

### Changed — performance

Sprint 20 compared Rucene with Lucene 10.5.0 on the `byTask` algorithms of
`lucene/benchmark/conf` (`tools/bench-compare`) and optimised Rucene's hot
paths, keeping Lucene's behaviour and file formats: #675, #676, #679–#682,
#685 (40 `perf` commits from `1f274d95` to `2c4f248c`, each naming its tasks;
seven of them include the `rucene-benchmark` harness in their scope).

* **Result at `2c4f248c`** (ratio R/L of Rucene to Lucene elapsed time; sprint
  20 FINDING of 2026-11-27): **17 of 20 algorithms take less total time in
  Rucene than in Lucene**, among them `standard` 0.70, `micro-standard` 0.56
  and `highlights` 0.64, and the `Warm` operation 0.42. Three take more:
  `collector` about 1.16, `sort-standard` about 1.11, `sloppy-phrase` about
  1.07. See [Known limitations](#known-limitations).
* **These figures predate a release fix.** They were measured at `2c4f248c`,
  before `0306398d` removed the batch `collect_stream` path of
  `BooleanScorer::score_window_single_scorer` (see [Fixed](#fixed)). That
  path was part of `49502b4b`, which reported −4.0 % instructions on
  `standard` search for the whole commit; the share given back by the
  removal was not measured, and no figure was re-measured after it.
* **Build target:** on x86-64 Linux, `.cargo/config.toml` builds the workspace
  for `target-cpu=x86-64-v3` (AVX2, FMA, BMI2). Builds of this workspace,
  tests included, therefore require such a CPU; a crate that depends on
  `rucene` does not inherit the setting. FMA contraction is not enabled, so
  scores stay bit-identical. #680, #681 (`9b3ca2ba`, `73ea161c`).
* **Safe vectorisable kernels** where Lucene vectorises: LZ4 16-byte copies,
  kNN lane accumulators (bit-identical results), 8-byte mismatch, UTF-16 to
  UTF-8 ASCII blocks, BM25 cache. No `unsafe` AVX2 kernels. #685 (`e6fd9fa6`).

### Changed — other

* `rucene-benchmark` compresses with the workspace `zlib-rs` backend of
  `flate2`: #611 (`482d07cc`).

### Fixed

* `BooleanScorer::score_window_single_scorer` collects one document at a
  time again, as Lucene does (`BooleanScorer.java:284-289`). The batch
  `collect_stream` path that `49502b4b` added for the no-score case drew one
  extra `rarely()` from the test framework's random source, which shifted
  every later draw: `search_wrappers_match_lucene` (37 of 1168 rows) and
  `test_geo_point_suite_draws_match_lucene` (7 of 132 rows) diverged from
  Lucene. `src/search/boolean_scorer.rs` is back to its state before
  `49502b4b` (`0306398d`).
* `%f` in the similarities' explanations is rounded as JDK 25 rounds it
  (1130 of 8025 `double` and 1104 of 12028 `float` rows differed): #657
  (`7c2d0766`).
* `SoftDeletesDirectoryReaderWrapper` applies soft deletes found in every
  doc-values type; before, soft-deleted documents of a binary doc-values field
  stayed visible: #663 (`412b9ff2`).
* `TotalTermFreqValueSource` and `SumTotalTermFreqValueSource` `getValues`
  return Lucene's null stand-in before `createWeight` and fail only on first
  use (`TotalTermFreqValueSource.java:62-65`): #669 (`f7151f46`).
* `reflectAsString` prints values as Java `String.valueOf` and, with
  `prependAttClass`, prefixes the Java attribute interface name: #642
  (`ef43efb2`, `9cd0b34f`).
* `TermQuery` and `TermInSetQuery` subclasses match as Java `instanceof`
  does: #613, #616, #617 (`568d2e58`).
* Test: the concurrent-merge-scheduler `merge_panic` test accepts the three
  outcomes Lucene's own `forceMerge` race gives: #638 (`82514e3d`).

### Removed

* `tools/kg`, the Python Knowledge Graph chain, replaced by `tools/kgsync`:
  #658 (`4ff33119`).
* The unused `tokio` dependency of `rucene` (`0306398d`).

### Known limitations

* **Slower than Lucene** at `2c4f248c` (sprint 20 FINDING of 2026-11-27):
  `collector` about 1.16, `sort-standard` about 1.11 and `sloppy-phrase` about
  1.07 in total (`sloppy-phrase` search 1.36 on the same index). Operations
  above 1.0: `standard` `SearchSameRdr` about 1.09–1.17; `sort-standard`
  `MAddDocs` 1.21 and `CloseIndex` 1.50; `collector` `ForceMerge` 1.27, and its
  `MAddDocs` drifts after round 0; some `english-porter`, `shingle` and `wstok`
  operations at 1.02–1.06.
* **Open performance findings**, not acted on: `collector` memory grows by
  about 280 MB per round (not traced); about 24 store-slice allocations per
  query (task cancelled); `IndexFileDeleter::check` on the merge thread
  (2.15 %); `Rc<RefCell>` shared postings in phrase matching (awaits a user
  decision); the UTF-16 term buffer (#686, in the backlog).
* **CPU requirement** of builds made in this workspace on x86-64 Linux: AVX2,
  FMA and BMI2 (see [Changed — performance](#changed--performance)).
* **Out-of-scope Lucene modules**: of the 28 listed for 0.1.0, this release
  ports `analysis/icu`, `benchmark`, `facet`, `highlighter`, `memory`,
  `spatial-extras`, `spatial-test-fixtures` and `spatial3d`. The other 20 are
  not ported. The ICU4J, spatial4j, s2-geometry and NekoHTML ports are limited
  to the parts these modules use.
* **Not on crates.io**: the crate name `rucene` is taken there by another
  project.
* The limitations of 0.1.0 on older index formats, `BEST_COMPRESSION` and Thai
  segmentation still apply.

## [0.1.0] - 2026-11-21

First release. It covers the whole history of the `develop` branch up to
`83d13c9`: 583 commits, 16 sprints, 565 completed `rmp` tasks.

Release notes: [`docs/releases/0.1.0.md`](docs/releases/0.1.0.md).

### Source of the coverage figures

The coverage figures below are **structural**: they count the Lucene types and
members that have a Rust counterpart, as the KG records them (`ask.py coverage`,
`ask.py absent`). They do not, on their own, prove behavioural equality; the
tests listed under each section are the behavioural evidence.

The KG was loaded from the `83d13c9` source tree. Its final audit
(`tools/kg/audit_kg.py`) reported one problem only, unrelated to the code: rmp
task #609, created during the sync, had no `Task` node. As a result, the graph's
own currency marker still reads `6bb0cb3`. The two commits differ in three files,
none of them ported library code (`Cargo.toml` `[profile.test]`,
`crates/rucene-codecs/tests/oracle/mod.rs`,
`crates/rucene-test-framework/src/jdk/stack_walker.rs`).

### Added — scope of the port

* **8 port modules in scope**: 7 modules of the Apache Lucene 10.5.0
  distribution, plus the randomizedtesting 2.8.1 runner that Lucene's tests run
  on. **28 Lucene modules are out of scope** (`Module.inScope = false`). See
  [Known limitations](#known-limitations-1).
* Every in-scope module reports `fullyPorted: true`: every in-scope top-level
  type `ported` or `notApplicable`, every nested type `ported` or `absorbed`,
  and **0 absent members** (`ask.py coverage`, `ask.py absent`).

| Lucene module | Crate | Top-level types ported | Nested types ported / absorbed | Members of in-scope types |
|---|---|---:|---:|---:|
| `lucene/core` | `rucene` | 1196 | 648 / 260 | 22542 |
| `lucene/analysis/common` | `rucene-analysis-common` | 498 | 116 / 0 | 5985 |
| `lucene/queryparser` | `rucene-queryparser` | 221 | 20 / 0 | 2122 |
| `lucene/test-framework` | `rucene-test-framework` | 210 (+2 not applicable) | 143 / 23 | 4115 |
| `lucene/queries` | `rucene-queries` | 157 | 90 / 0 | 2138 |
| randomizedtesting 2.8.1 `randomized-runner` | `randomizedtesting` | 95 | 28 / 21 | 909 |
| `lucene/codecs` | `rucene-codecs` | 86 | 92 / 7 | 2345 |
| `lucene/sandbox` (`FuzzyLikeThisQuery.java` only) | `rucene-sandbox` | 1 | 3 / 0 | 31 |

Of the member names that do not match Lucene's literally, the KG triage records
3394 as present under another name (`renamed`) and 301 as not applicable to Rust
(`na`), counted per `portTriageUnit`.

### Added — `rucene` (Lucene Core)

Top-level types ported per Lucene package (KG, `lucene/core`, `portScope = 'in'`;
all ported):

| Package | Types | Package | Types |
|---|---:|---|---:|
| `util` | 282 | `store` | 63 |
| `search` | 280 | `internal` | 55 |
| `index` | 203 | `analysis` | 53 |
| `codecs` | 125 | `geo` | 27 |
| `document` | 108 | | |

* **`store`**: directories, inputs and outputs, lock factories, `IOContext`.
  `NativeFSLockFactory` takes the same POSIX `fcntl` record lock the JDK takes,
  so a Rucene writer and a Lucene writer exclude each other
  (`Cargo.toml`, `rustix` comment; `tests/native_fs_lock_interop.rs`).
  Evidence: `tests/portability/io_context_contracts.rs`,
  `tests/portability/store_analysis_contracts.rs`, `tests/store_portability.rs`.
* **`index`**: `IndexWriter` (flush, commit, merges, deletes and updates, soft
  deletes, index sorting, `addIndexes`), readers and NRT, `IndexFileDeleter`,
  deletion policies, `CheckIndex`. Evidence: the `tests/index_writer_*.rs`
  integration tests, `tests/portability/{flush_files,indexing_chain,deletion_policy,index_file_deleter,delete_by_query}.rs`.
* **`search`**: queries, scorers, collectors, similarities, kNN search, sorting.
  Evidence: `tests/portability/{similarity_scores,multi_term_queries,scoring_queries,dv_range_feature_queries,knn_variants,search_domain}.rs`,
  `tests/search_on_disk.rs`.
* **`codecs`**: the formats of `lucene/core` 10.5.0 (`lucene90`, `lucene94`,
  `lucene95`, `lucene99`, `lucene103`, `lucene104` under `src/codecs/`), HNSW
  graphs and scalar quantization. See
  [Index compatibility](#added--index-compatibility-with-lucene-1050).
* **`document`**, **`geo`**: fields, points, ranges, geo points and shapes.
  Evidence: `tests/portability/{geo_shapes,inet_address_point,vector_point}.rs`.
* **`util`**: `BytesRef`, bit sets, packed ints, FSTs, automata, BKD, HNSW.
  Evidence: `tests/portability/{fst_arcs_buffer,fst_enum_reader,bkd_doc_ids,bkd_writer_layout,hnsw_graph,token_stream_to_automaton,prefix_coded_terms}.rs`.
* **`analysis`**: the core analysis API, `StandardTokenizer`,
  `StandardAnalyzer`. Evidence: `tests/portability/analysis_tokens.rs`,
  `tests/portability/utf16_offsets.rs`.
* **Panama vectorization**: the scalar and vectorized kernels match Lucene's
  results. Evidence: `tests/portability/panama_vectorization.rs`.

### Added — other workspace crates

* **`rucene-codecs`** (`lucene/codecs`): `SimpleText`, `blockterms`,
  `blocktreeords`, `bloom`, `memory` (`FSTPostingsFormat`,
  `DirectPostingsFormat`), `uniformsplit` and its `sharedterms` package,
  `bitvectors`. Evidence: `crates/rucene-codecs/tests/*_oracle.rs` (oracle parity
  with `lucene-codecs` 10.5.0) and the `base_*_format_codecs.rs` suites, which
  run Lucene's `Base*FormatTestCase` classes on these formats.
* **`rucene-analysis-common`** (`lucene/analysis/common`): analyzers, tokenizers,
  token filters and char filters, with the module's 130 SPI factories
  (`README.md`). It emulates the part of JDK 25 the module calls (locale case
  mapping, charsets, `BreakIterator`, `Collator`, regular expressions),
  verified against a JDK 25 oracle. Evidence:
  `crates/rucene-analysis-common/tests/analysis_oracle*.rs`.
* **`rucene-queries`** (`lucene/queries`): function queries and value sources,
  intervals, spans, payload queries, more-like-this (sprint 13).
* **`rucene-queryparser`** (`lucene/queryparser`): classic, flexible, simple,
  surround, complex-phrase, extendable and XML query parsers (sprint 13).
* **`rucene-sandbox`** (`lucene/sandbox`): `FuzzyLikeThisQuery` only.
* **`rucene-cli-example`** (binary `rucene-cli`): a command-line example that
  indexes and searches the USGS earthquake catalog (sprint 10). Not a Lucene
  module.
* **`rucene-cli-base`** (binary `rucene-base`): a command-line example with one
  index per Portal BASE (Portuguese public procurement) entity and pt-PT
  accent-insensitive search (sprint 14). Not a Lucene module.

### Added — index compatibility with Lucene 10.5.0

* **Default codec `Lucene104`**, in both directions
  (`specs/compatibility.md` §2). `tests/portability/index_interop.rs`
  (`rucene_and_lucene_accept_each_others_indexes`) writes the same corpus with
  both sides (every field kind: postings with positions, offsets and payloads,
  stored fields, term vectors, the five doc-values types, points, float and byte
  kNN vectors; deletes, doc-values updates, five commits, force-merges). Lucene
  opens Rucene's index and runs `CheckIndex` at `Level.MAX_VALUE`; Rucene opens
  Lucene's index and runs its own `CheckIndex`; both run the same query set on
  both indexes and the four reports must agree. A flipped byte is the positive
  control.
* **Byte-for-byte equality with Lucene's output**, file by file, for stored
  fields (`.fdt`, `.fdx`, `.fdm`), term vectors, norms, doc values (`.dvd`,
  `.dvm`), points and BKD, kNN vectors, scalar-quantized vectors, postings, and
  the files that seal a segment (`.fnm`, `.si`, compound files). Evidence:
  `tests/portability/{stored_fields,term_vectors,norms,doc_values,points,bkd_writer_layout,vectors,scalar_quantized_vectors,indexing_chain,seal_bytes}.rs`.
* **`lucene/codecs` formats**: for `SimpleText`, `blockterms`,
  `BlockTreeOrdsPostingsFormat`, `BloomFilteringPostingsFormat`,
  `DirectPostingsFormat`, `UniformSplitPostingsFormat` and its `sharedterms`
  variant, and `HnswBitVectorsFormat`, the oracle tests check that Rucene writes
  Lucene's bytes, that it reads what Lucene reads, that Lucene reads what Rucene
  writes, and that corrupted files raise Lucene's errors
  (`crates/rucene-codecs/tests/{simpletext,blockterms,blocktreeords,bloom,memory,uniformsplit,bitvectors}_oracle.rs`).
  `FSTPostingsFormat` is covered by Lucene's own `TestFSTPostingsFormat` suite
  (`base_postings_format_codecs.rs`).
* `BEST_COMPRESSION` stored fields are byte-identical only with the `zlib-c`
  feature (see [Known limitations](#known-limitations-1)).

### Added — test framework and test suite

* **`randomizedtesting`** (randomizedtesting 2.8.1 runner) and
  **`rucene-test-framework`** (`lucene/test-framework`) are ported, so Lucene's
  own test classes run in Rust on the ported randomized runner (KG coverage
  above; sprint 9 "Port Tests Framework", which holds rmp #361–#403 and
  #511–#529).
* **Test suite: 5330 tests** (nextest, every crate but `randomizedtesting`,
  which runs under `cargo test` beside it), all passing on this tree:
  rucene 3350, rucene-test-framework 1098, rucene-analysis-common 400,
  rucene-codecs 195, rucene-queryparser 98, rucene-queries 81, rucene-cli-base
  62, rucene-cli-example 44, rucene-sandbox 2. Evidence:
  `junit.xml` of the run of 2026-11-20 (see the release notes).
* **Java oracles**: many tests run Lucene 10.5.0 on a JVM and compare results;
  they fail, rather than skip, when Java or the Lucene jars are missing
  (`README.md`, "Java-oracle tests").
* **Fuzz tests** for the parsers of index bytes: `tests/fuzz/*.rs`
  (codec headers, stored fields, term vectors, norms, doc values, index file
  deleter, points, vectors).

### Added — licensing and attribution

* **`NOTICE`** at the repository root. It carries the Apache Lucene 10.5.0
  attributions, taken from Lucene's `NOTICE.txt` and limited to the material
  Rucene embeds: Brics Automaton, the moman/finenight Levenshtein tables,
  `WeakIdentityMap`, LZ4, the Snowball stemmers and stopword lists, KStem, the
  Jacques Savoy stopword lists and light stemmers, and the Unicode-derived
  word-break test data. It also attributes the ICU 79.1 Thai word list
  (`crates/rucene-analysis-common/resources/icu/thaidict.txt`), distributed
  under the Unicode License V3.

### Known limitations

* **Out-of-scope Lucene modules (28)**, not ported: `analysis/icu`,
  `analysis/kuromoji`, `analysis/morfologik`, `analysis/nori`,
  `analysis/opennlp`, `analysis/phonetic`, `analysis/smartcn`,
  `analysis/stempel`, `backward-codecs`, `benchmark`, `benchmark-jmh`,
  `classification`, `core.tests`, `demo`, `expressions`, `facet`, `grouping`,
  `highlighter`, `join`, `luke`, `memory`, `misc`, `monitor`, `replicator`,
  `spatial-extras`, `spatial-test-fixtures`, `spatial3d`, `suggest` (KG,
  `Module.inScope = false`). `lucene/sandbox` is limited to
  `FuzzyLikeThisQuery`.
* **No older index formats.** `backward-codecs` is out of scope, so Rucene
  reads only the formats Lucene 10.5.0's `lucene/core` and `lucene/codecs`
  write; it does not open indexes in formats that only `backward-codecs` reads
  (`specs/compatibility.md` §2).
* **968 declared divergences from Lucene 10.5.0** (KG `Divergence` nodes, one
  per declaration in the code; `ask.py divergences --file` / `--type` lists
  them): rucene 656 (`search` 228, `index` 113, `util` 108, `document` 48,
  `store` 46, `codecs` 55, `internal` 34, `analysis` 21, `geo` 2, `error` 1),
  rucene-test-framework 105, rucene-analysis-common 58, rucene-queryparser 49,
  rucene-queries 45, randomizedtesting 41, rucene-codecs 13, rucene-sandbox 1.
  Each is documented at its point of divergence, stating what Lucene does and
  why the port differs.
* **`BEST_COMPRESSION` stored fields** are byte-identical to Lucene's only with
  the `zlib-c` feature, which needs a C compiler. The default `zlib-rs` backend
  writes streams Lucene reads, but the bytes differ: 18 of 80 measured inputs
  matched JDK 21 `Deflater`, against 80 of 80 for C zlib (`Cargo.toml`).
  `BEST_SPEED`, the default mode, is byte-identical with either backend.
* **Thai segmentation**: `ThaiTokenizer` reads the JDK's Thai dictionary from an
  installed JDK; without one it falls back to the ICU 79.1 word list, which can
  split Thai text differently from Lucene (`README.md`).
* **Two test-framework classes are not applicable**: `TestSecurityManager` and
  `TestObjectInputFilterFactory` (KG, `portState = 'notApplicable'`).
* **Out-of-scope findings recorded in `rmp`**: the sprint logs hold 29
  `FINDING` entries marked out of scope and recorded without action (sprints 7,
  8, 9, 10, 11, 12, 13, 15 and 16). Their current state was not re-verified
  for this release, except: the licence mismatch (sprint 7) is resolved, every
  manifest declares MIT; the 91 `clippy` errors (sprint 10) are resolved,
  `clippy -D warnings` passes; the assertions-off failures (sprint 15) were
  fixed by rmp #576; the missing `NOTICE` file (sprint 12) is added in this
  release (see [Licensing and attribution](#added--licensing-and-attribution)).

[Unreleased]: https://github.com/FlavioCFOliveira/Rucene/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/FlavioCFOliveira/Rucene/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/FlavioCFOliveira/Rucene/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/FlavioCFOliveira/Rucene/releases/tag/v0.1.0
