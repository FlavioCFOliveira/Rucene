# randomizedtesting oracle harness

Java programs that run randomizedtesting and JDK 25 on fixed inputs and
write the fixtures (`../*.tsv`) the crate's parity tests (`src/tests/`) read.

* **Rebuild:** `./regenerate.sh [LUCENE_VERSION] [ORACLE...]` (JDK 25; jars
  from `~/.m2` or `$M2_REPO`; checkouts of both projects at the release tags of
  the version, in `$LUCENE_SRC` and `$RANDOMIZEDTESTING_SRC`: the header of the
  script lists them all, and a missing one is an error). The version is one of
  `tests/jvm_fixture/mod.rs`, which gives the randomizedtesting version that
  goes with it and the default. It compiles every `src/**/*.java`, runs each
  class in `oracles.txt` (or only the named ones) with the output directory as
  its argument, copies the `*.tsv` files to `tests/fixtures/` and the JDK data
  lists to `src/jdk/data/`.
* **Versions of the committed fixtures:** Lucene 10.6.1 and randomizedtesting
  2.9.2 (`./regenerate.sh 10.6.1`), except `../time_zone_hours.tsv`, which
  follows the tzdata release of the JDK that wrote it and matches the tables of
  `src/jdk/data/` (2026e). A file whose new output differs only in identity hash
  codes, thread ids or set order was left as it was.
* **Format:** tab-separated rows, `#` comment lines. A sequence of values is
  `OracleSupport.Rec`: an FNV-1a 64-bit digest over the little-endian bytes
  of each value (`int`/`long` as is, `float`/`double` by raw bits, `boolean`
  as one byte, `byte[]` and `String` prefixed by a 4-byte length, strings as
  UTF-16 code units) plus the first value. Strings in inputs are written as
  hex UTF-16 code units joined by `.` (`-` when empty); errors as
  `class<TAB>message`. The Rust side is `src/tests/mod.rs` (`Rec`, `rows`,
  `from_units`, `java_error`).
* **Extend:** add a class under `src/com/carrotsearch/randomizedtesting/`
  (that package reaches the package-private members), use `OracleSupport`
  (`Rec`, `units`, `err`, `seeds`, `tryRecord`), write its own `*.tsv` names
  into the directory it receives, list it in `oracles.txt`, and add the Rust
  test module that reads the new files.
* **Lucene oracles:** the classes under `src/org/apache/lucene/` drive
  Lucene (`lucene-core`, `lucene-codecs`, `lucene-test-framework`, on
  Hamcrest 2.2) for the other crates of the workspace. Each writes its files
  into `<out>/<crate>/`; `regenerate.sh` copies the `*.tsv` files to
  `crates/<crate>/tests/fixtures/` and the JDK data lists to
  `crates/<crate>/src/jdk/data/`. Their temporary directories are masked as
  `$D` and identity hash codes as `@HASH`.
* **`SimpleText` oracles:** `org.apache.lucene.codecs.simpletext.SimpleTextOracle`
  writes `crates/rucene-codecs/tests/fixtures/simpletext_*.tsv` (every file of
  the indexes it writes with `SimpleTextCodec`, what Lucene reads back, the
  errors of corrupted copies, the service lookups). Its reader,
  `SimpleTextReadOracle.java`, depends only on `lucene-core` and
  `lucene-codecs`: `crates/rucene-codecs/tests/simpletext_oracle.rs` also
  launches it as a single source file (`java -cp <jars>
  SimpleTextReadOracle.java <dir>`) on the indexes Rucene writes.
* **The other `lucene/codecs` formats:**
  `org.apache.lucene.codecs.simpletext.PostingsFormatOracle <prefix> <kind>
  <format> <extension>...` (one line per format in `oracles.txt`) writes the
  corpus of `SimpleTextOracle` (`nocfs`, `cfs`, `edge`) with `Lucene104Codec`
  routing every field but `e_id` (`kind` `postings`, `format` an SPI name,
  `BloomFilter(Lucene104)`, or `UniformSplit(t,d,h)` /
  `SharedTermsUniformSplit(t,d,h)` for the formats built with those block
  settings and `dictionaryOnHeap`) or the byte-vector fields (`kind` `knn`)
  to the format, and records `crates/rucene-codecs/tests/fixtures/<prefix>_files.tsv`,
  `_reads.tsv` (`SimpleTextReadOracle.dump`), `_enum.tsv` (ords, term states
  and intersections; `postings` only), `_enum_da.tsv` (the same trace from a JVM
  without assertions, when `_enum.tsv` holds an `AssertionError`), `_errors.tsv` (three corruptions of each
  given extension) and `_spi.tsv`. The `UniformSplit` formats also write a
  `shared` case (`writeShared`: terms that occur in several fields, every
  postings index option, three batches with deletions, `forceMerge(1)`) into
  `_files.tsv`, `_reads.tsv` and `_enum.tsv`. The Rust side is
  `crates/rucene-codecs/tests/oracle/mod.rs` (`FormatOracle`), shared by one
  test file per format family; its `java -cp` run of `SimpleTextReadOracle.java`
  adds `lucene-test-framework` (with randomizedtesting and JUnit) for the
  blockterms assemblies, which only that jar registers.
* **The `Base…FormatTestCase` suites (rmp #351):**
  `org.apache.lucene.tests.index.BaseFormatSuitesOracle` runs
  `TestPostingsSuiteDraws` (the inherited cases of `BaseIndexFileFormatTestCase`
  and `BasePostingsFormatTestCase` on `TestUtil.alwaysPostingsFormat(new
  Lucene104PostingsFormat())`, as `TestLucene104PostingsFormat` binds them) with
  `JUnitCore` on the master seeds `DEADBEEF`, `1` and `C0FFEE`, and writes
  `crates/rucene-test-framework/tests/fixtures/base_postings_draws.tsv`: per seed,
  the next `random().nextLong()` of each test's randomness after the test (in
  `tearDown()`, before `super.tearDown()`), that of the class randomness after the
  class, the failures and assumption failures and the `#counts` row. The Rust
  side is `crates/rucene-test-framework/tests/base_postings_format_suites.rs`
  (`test_postings_suite_draws_match_lucene`). It runs `TestStoredFieldsSuiteDraws`
  the same way (the inherited cases of `BaseStoredFieldsFormatTestCase` on
  `TestUtil.getDefaultCodec()`, as `TestLucene90StoredFieldsFormat` binds them)
  and writes `base_stored_fields_draws.tsv`, read by
  `crates/rucene-test-framework/tests/base_stored_fields_format_suites.rs`
  (`test_stored_fields_suite_draws_match_lucene`). It runs, the same way and
  on `TestUtil.getDefaultCodec()`, `TestTermVectorsSuiteDraws`,
  `TestNormsSuiteDraws`, `TestCompoundSuiteDraws`, `TestLiveDocsSuiteDraws` and
  `TestDocValuesSuiteDraws` (rmp #352, #353; the last extends
  `BaseCompressingDocValuesFormatTestCase`, so it covers the three doc values
  suites), and writes `base_term_vectors_draws.tsv`, `base_norms_draws.tsv`,
  `base_compound_draws.tsv`, `base_live_docs_draws.tsv` and
  `base_doc_values_draws.tsv`, read by the matching
  `crates/rucene-test-framework/tests/base_*_format_suites.rs` through
  `tests/suite_draws/mod.rs` (`assert_draws_match`). For rmp #354 and #355 it
  also runs `TestPointsSuiteDraws`, `TestKnnVectorsSuiteDraws`,
  `TestFieldInfosSuiteDraws`, `TestSegmentInfosSuiteDraws` (each on
  `TestUtil.getDefaultCodec()`, with the members of the core subclass they
  name), `TestCheckIndexSuiteDraws` (the members of `TestCheckIndex`),
  `TestThreadedSuiteDraws` (the members of `TestNRTThreads`) and
  `org.apache.lucene.index.TestMergePolicySuiteDraws` (the members of
  `TestTieredMergePolicy`, in that package for the package-private
  `TieredMergePolicy.getMaxAllowedDocs`; `DRAWS` is public for it), and
  writes `base_points_draws.tsv`, `base_knn_vectors_draws.tsv`,
  `base_field_infos_draws.tsv`, `base_segment_infos_draws.tsv`,
  `base_merge_policy_draws.tsv`, `base_check_index_draws.tsv` and
  `threaded_draws.tsv`, read by `base_points_format_suites.rs`,
  `base_knn_vectors_format_suites.rs`, `base_field_info_format_suites.rs`,
  `base_segment_info_format_suites.rs`, `base_merge_policy_suites.rs`,
  `base_test_check_index_suites.rs` and
  `threaded_indexing_and_searching_suites.rs`. Further arguments after the
  output directory name the files to write (all of them when there are none).
* **Serial merges (`base_doc_values_draws.tsv`):** a background
  `ConcurrentMergeScheduler` merge races `getReader()` in Lucene itself, so
  some draws depend on the time a merge takes. `shadow/` holds a copy of
  Lucene 10.6.1's `ConcurrentMergeScheduler` that, with the system property
  `rucene.oracle.serialMerges`, runs each merge on the calling thread (without
  it, it is Lucene's class); `regenerate.sh` compiles it apart and puts it on
  `BaseFormatSuitesOracle`'s class path alone. The Rust test does the same
  with `LuceneTestCase::set_merge_scheduler_hook`.
* **Caching policy (`threaded_draws.tsv`):** `TestThreadedSuiteDraws` installs
  a `QueryCachingPolicy` without draws, because
  `LuceneTestCase.MAYBE_CACHE_POLICY` draws once per segment searched and the
  segments of a near-real-time reader depend on the indexing threads.
* **The test codecs:** `org.apache.lucene.tests.codecs.TestCodecsOracle`
  writes `crates/rucene-test-framework/tests/fixtures/testcodecs_*.tsv`: the
  `nocfs` and `cfs` corpus of `SimpleTextOracle.writeCorpus` (public for it)
  written with each codec of `lucene-test-framework`'s `asserting`,
  `cheapbastard`, `compressing` and `vector` packages (`_files.tsv`), the
  error of each misuse of an `Asserting` object (`_misuse.tsv`), the bounds
  and cranky methods of every draw a `CrankyCodec` makes while writing the
  corpus (`_cranky_draws.tsv`), the first failure per seed (`_cranky_seeds.tsv`)
  and `CompressingCodec`'s random factories per seed
  (`_compressing_random.tsv`). It also runs `PostingsFormatOracle.run` (the
  body of `PostingsFormatOracle.main`, with the crate directory and a supplier
  of the format, called once per corpus) for the postings formats of rmp #341
  into `rucene-test-framework/`: `tc_bloom_*` (`TestBloomFilteredLucenePostings`),
  `tc_rot13_*` and `tc_strot13_*` (the two Rot13 `UniformSplit` formats, with
  their `shared` case) and `tc_mockrandom_s{1,2,3}_*` (`new
  MockRandomPostingsFormat(new Random(seed))`, a new one per corpus), with
  `_enum_da.tsv` (from a JVM without assertions) for those whose `_enum.tsv`
  holds an `AssertionError`; the
  blockterms formats reuse `rucene-codecs`' `fixedgap_*`, `vargap_fixed_*` and
  `vargap_docfreq_*`. `RAMOnlyPostingsFormat` cannot write the corpus (offsets,
  `DOCS` fields): `testcodecs_ramonly_corpus.tsv` records each root cause,
  and `_files.tsv`, `_reads.tsv` (`TestCodecsOracle.ramOnlyTrace`) and
  `_enum.tsv` the `ramonly` index of `writeRamOnly`, written and read in the
  oracle's JVM with the instance found by name. `testcodecs_misuse_da.tsv`,
  `testcodecs_ramonly_reads_da.tsv` and `testcodecs_ramonly_corpus_da.tsv` hold
  the same rows from a JVM without assertions, for a release build. `testcodecs_rot13_flags.tsv`
  holds the Rot13 encoding flags, `testcodecs_spi.tsv` the 20 entries of the
  crate's service files. The Rust side is
  `crates/rucene-test-framework/tests/test_codecs_oracle.rs`, which includes
  the corpus helpers of `crates/rucene-codecs/tests/oracle/mod.rs`; its
  `fixture()` reads a crate's own fixture, or `rucene-codecs`' when the crate
  has none of that name. To refresh only these fixtures, run
  `TestCodecsOracle` alone (as `regenerate.sh` does) and copy the new files.
* **The helpers of `org.apache.lucene.tests.util` (rmp #342):**
  `org.apache.lucene.tests.util.TestUtilOracle` writes
  `crates/rucene-test-framework/tests/fixtures/testutil_*.tsv`: `English`
  (`_english.tsv`), every `TestUtil` random generator per parameter set and
  seed (`_generators.tsv`: digest of 40 results, the `nextLong()` left next,
  the first result of the first seed), the `randomPattern` sequences
  (`_patterns.tsv`), `LineFileDocs` over the embedded `europarl.lines.txt.gz`
  (`_linefiledocs.tsv`), `AutomatonTestUtil` (`_automaton.tsv`, with
  `randomSingleAutomaton` called by reflection), `FSTTester.doTest`
  (`_fsttester.tsv`: FST bytes, node and arc counts, random state) and the
  comparators and ULP checks (`_compare.tsv`), the other `TestUtil` members
  (`_members.tsv`: `reduceOpenFiles` on a live writer per merge policy and
  scheduler, `getPostingsFormat`/`getDocValuesFormat` per codec,
  `cloneDocument`, `addIndexesSlowly`, `assertConsistent` messages) and
  `RamUsageTester` (`_ramusage.tsv`). The Rust side is
  `crates/rucene-test-framework/tests/test_util_oracle.rs`, `test_util_index.rs`
  (`_members.tsv`) and `ram_usage_tester_oracle.rs` (`_ramusage.tsv`).
* **The time-zone rules (rmp #357 block 5):**
  `org.apache.lucene.tests.util.TimeZoneOracle` (run with `--add-opens
  java.base/sun.util.calendar=ALL-UNNAMED`, which `regenerate.sh` passes)
  writes `crates/rucene-test-framework/tests/fixtures/time_zone_hours.tsv`:
  per ID of `TimeZone.getAvailableIDs()`, sorted, the number of instants of
  the zone's grid and the FNV-1a digest of each (instant, `HOUR_OF_DAY`)
  pair, the hour read from a new `GregorianCalendar` over a fresh
  `TimeZone`. The grid is the extremes of `long`, `t - 1, t, t + 1` for every
  instant of the zone's `ZoneInfo` transition table, `e - 1, e` for every
  offset change of its last rule found in the years of `YEARS`, and 64 draws
  of `TestUtil.nextLong(new Random(row), 0, Long.MAX_VALUE)`. It also writes
  `alcoholic_hours.tsv`: per seed, `LuceneTestCase.randomTimeZone(new
  Random(seed))` and the `HOUR_OF_DAY` and `maxMergeSize` of `new
  AlcoholicMergePolicy(tz, new Random(seed))`. The Rust side is
  `crates/rucene-test-framework/tests/time_zone_oracle.rs` and the unit test
  of `src/index/alcoholic_merge_policy.rs`; the rules themselves come from
  `tools/gen/TimeZoneRules.java`.
* **The collator (rmp #349):** `org.apache.lucene.tests.util.CollatorOracle`
  writes `crates/rucene-test-framework/tests/fixtures/collator.tsv`: the
  rules of `Collator.getInstance(Locale.ROOT)`; a grid of strings compared
  with each other by the root collator and by `new RuleBasedCollator(rules)`
  for the rule sets of `RuleBasedCollator`'s javadoc and one set per rule
  feature (contraction, expansion, `@`, `!`, reordering and quoting by the
  rules' canonical decomposition), at every strength and decomposition; the
  collation keys; the rules that do not parse; and 4000 random pairs of
  `TestUtil.randomUnicodeString` / `randomRealisticUnicodeString` with the
  root collator's results and `LuceneTestCase.collate`. Read by
  `crates/rucene-test-framework/tests/collator_oracle.rs`; the collator's data
  comes from `tools/gen/CollatorData.java`.
* **The store wrappers of `org.apache.lucene.tests.store` (rmp #343):**
  `org.apache.lucene.tests.store.MockDirectoryWrapperOracle` writes
  `crates/rucene-test-framework/tests/fixtures/mdw_index.tsv` (the files, as
  hex, of a small index written with the default codec: 5 documents, a stored
  `StringField` and a `TextField`, no compound files, no doc values),
  `mdw_corpus.tsv` (the files of the corpus of `SimpleTextOracle.writeCorpus`
  written with the default codec, `nocfs` and `cfs`) and `mdw_steps.tsv`: per scenario, seed and step, the call and its outcome
  (`ok<TAB>value` or `err<TAB>class<TAB>message`, plus the cause of a plain
  `RuntimeException`). The scenarios drive `MockDirectoryWrapper` over a
  `ByteBuffersDirectory` with fixed seeds: random `IOException`s on write and
  on open, open-file tracking and the close-time checks, `Failure`s (counting
  the failure points of each call, and firing on a `deleteFile` stack frame),
  disk full, `crash()` of synthetic unsynced files (`alwaysCorrupt` too),
  `crash()`, `checkIndexOnClose`, `corruptUnknownFiles` and the
  unreferenced-files check over the index, the slow open/closers and
  throttling; and `SerialIOCountingDirectory` counts on a fixed read pattern,
  `CorruptingIndexOutput` and `RawDirectoryWrapper`; and the corpus read in
  full through the wrapper (a `DirectoryReader` opened and closed, `CheckIndex`
  at `MIN_LEVEL_FOR_SLOW_CHECKS`, the wrapper closed, which fails while a
  reader left an input open). Each scenario that draws
  ends with the wrapper's next `randomState.nextLong()`, which pins the number
  of draws. The Rust side is
  `crates/rucene-test-framework/tests/mock_directory_wrapper_oracle.rs`, which
  replays every scenario and compares the rows. The segment ids of
  the index and the corpus are random, so the three files change together on
  every run and must be copied together.
* **The index readers and wrappers of `org.apache.lucene.tests.index` (rmp #344):**
  `org.apache.lucene.tests.index.IndexWrappersOracle` (listed after
  `MockDirectoryWrapperOracle`, whose `mdw_corpus.tsv` it reads from the
  output directory; to run it alone, copy the committed
  `crates/rucene-test-framework/tests/fixtures/mdw_corpus.tsv` there first)
  writes `crates/rucene-test-framework/tests/fixtures/iw_wrappers.tsv`: per
  corpus case (`nocfs`, `cfs`), scenario and step, `ok<TAB>value` or
  `err<TAB>class<TAB>message` (identity hashes masked as `@HASH`, thread ids
  as `#N`). Per leaf of each wrapper (`AssertingDirectoryReader`,
  `AllDeletedFilterReader`, `FieldFilterLeafReader` with and without negation,
  `MismatchedDirectoryReader`/`MismatchedLeafReader`/`MismatchedCodecReader`
  for three seeds, `MergingDirectoryReaderWrapper`, `MergingCodecReader`,
  `MergeReaderWrapper`): `toString()`, document counts, live docs (and whether
  they are a `LiveDocs`), which accessors answer for a fixed set of fields, the
  cache-helper identity relations, the field numbers the stored fields report,
  and the digest (`OracleSupport.Rec`'s line digest and the line count) of
  `SimpleTextReadOracle.dumpLeaf` (public, with a `codec=null` line for a leaf
  that is not a `SegmentReader`) through the wrapper, its `   live` impact lines
  digested apart, with the dump's `leaf`/`live`/`fi` lines in full. It also
  records `MismatchedLeafReader.shuffleInfos` for every seed of the grid and the
  `nextLong()` each `Mismatched*` wrapper leaves; `PerThreadPKLookup` lookups,
  `reopen` and two segments holding the same ids (`pkdup`);
  `OwnCacheKeyMultiReader`'s key and listeners; the class each directory
  wrapper's reopen returns; each wrapper's life cycle (the wrapped reader
  closed, the wrapper closed); the misuse of the asserting views; and
  `PointsStackTracker` fed by the `compare` calls of an intersection over an
  index of 5000 points (`points`). The Rust side is
  `crates/rucene-test-framework/tests/index_wrappers_oracle.rs`, which replays
  every scenario and compares the rows, except those its `DECLARED` list names
  with their reason; `IW_DUMP_DIR=<dir>` makes it write each dump in full.
* **The search wrappers of `org.apache.lucene.tests.search` (rmp #345):**
  `org.apache.lucene.tests.search.SearchWrappersOracle` (listed after
  `MockDirectoryWrapperOracle`, whose `mdw_corpus.tsv` it reads from the
  output directory) writes
  `crates/rucene-test-framework/tests/fixtures/search_wrappers.tsv`: per corpus
  case (`nocfs`, `cfs`), scenario and step, `ok<TAB>value` or
  `err<TAB>class<TAB>message`. The corpus scenarios run inside the suite
  `TestSearchWrappersScenarios` under `RandomizedRunner` (`tests.seed`
  `5EA4C4E5`), because `AssertingLeafCollector` draws `rarely()` from the test
  context; the suite's last row is the context's next `random().nextLong()`.
  They record the top hits (doc and score bits), total hits, count and top
  explanation (match, value bits, description) of term, boolean (`SHOULD`,
  `MUST`, `FILTER`, `MUST_NOT`), phrase, prefix, wildcard, point-range,
  field-exists, constant-score, boost, disjunction-max, match-all/none and kNN
  queries and of the `AssertingQuery`, `RandomApproximationQuery`,
  `BlockScoreQueryWrapper` and `DisablingBulkScorerQuery` wrappers, through
  `AssertingIndexSearcher` (seeds 1, 2, 3, each ending with the searcher's
  next `nextLong()`), `ScorerIndexSearcher`, and an `AssertingIndexSearcher`
  whose similarity is `AssertingSimilarity(RandomSimilarity)`; the misuse of
  `AssertingScorer` (and of its two-phase view), `AssertingCollector`,
  `AssertingLeafCollector`, `AssertingBulkScorer`, `AssertingWeight` and its
  scorer supplier, `AssertingMatches`/`AssertingMatchesIterator`,
  `AssertingQuery`, `AssertingIndexSearcher.search` and
  `RandomApproximationQuery.RandomTwoPhaseView`, with Java's message; and
  `FixedBitSetCollector`, `DummyTotalHitCountCollector`,
  `BulkScorerWrapperScorer` and `DisablingBulkScorerQuery` over a term without
  postings (Java's `NullPointerException`). Outside the runner it records
  `RandomSimilarity`'s pick per field, its `toString()` and the next draw for a
  grid of seeds, and `AssertingSimilarity`'s `toString()`. After the suite's
  `ctx` row, `SearcherChecksOracle` (rows written last, after the `sim` rows;
  `nocfs` corpus; run with the class's shared executor set to `null` and no
  default query cache, so that every draw happens on the test thread) records:
  the searcher `LuceneTestCase.newSearcher` builds for a sequence of calls of
  each overload (asserting or plain, reader wrapped or not, leaves, timeout,
  caching policy, slices), the reader `wrapReader`/`maybeWrapReader` returns
  (class kind, leaves, counts, hits of a term); `QueryUtils.check(random, q,
  s)` for the query set, pass or Java's message; `CheckHits` on correct and
  deliberately wrong expectations (`checkHitCollector`, `checkHits`,
  `checkDocIds`, `checkHitsQuery`, `checkEqual`, `hits2str`, `topdocsString`,
  `checkNoMatchExplanations`, deep `checkExplanations`, `checkMatches`,
  `checkTopScores` per query, `verifyExplanation` within and outside its
  tolerances); and the `Scorer` branch of `AssertingLeafCollector` (a `Scorer`
  reaching a collector, a score read during a batch, the `AssertingScorer`
  state carried across calls, an `AssertingScorer` passed through unchanged,
  nested collectors); and sorted searches (`sorted_search`: per sort and query,
  `search(Query, int, Sort)` through `CheckHits.ExplanationAssertingSearcher`,
  `search(Query, int, Sort, true)`, `searchAfter(ScoreDoc, Query, int, Sort)`
  and its scoring overload, each hit as `FieldDoc.toString()`; their argument
  errors; and a similarity whose explanations exceed the score, which fails
  only the explanation-checking searcher); each group ends with the context's
  next draw. The Rust
  side is `crates/rucene-test-framework/tests/search_wrappers_oracle.rs`,
  which replays every scenario (the suite through the port's runner) and
  compares the rows.
* **The analysis mocks of `org.apache.lucene.tests.analysis` (rmp #346) and
  `BaseTokenStreamTestCase` (rmp #357):**
  `org.apache.lucene.tests.analysis.AnalysisMocksOracle` writes
  `crates/rucene-test-framework/tests/fixtures/analysis_mocks.tsv`, one row
  per scenario, seed and step (`scenario<TAB>seed<TAB>step<TAB>value...`). It
  runs inside the suite `TestAnalysisMocksScenarios` under `RandomizedRunner`
  (`tests.seed` `1DB1C0DE`), and every scenario that draws from the test
  context runs in `runWithPrivateRandomness(new Randomness(seed,
  RandomSupplier.DEFAULT))`, so its draws depend on the seed of the grid
  only. A token stream is dumped as its tokens (term, start and end offset,
  position increment and length, type, payload, flags, term frequency and
  keyword flag, `-` for an absent attribute, strings as hex UTF-16 units),
  `end:` and the attributes after `end()`, an exception ending the dump with
  `!class<TAB>message`. The scenarios: `tok`, `MockTokenizer` over six
  patterns (`WHITESPACE`, `KEYWORD`, `SIMPLE`, `[A-Z][a-z]*`, `..`, `.`) and
  a ten-text corpus (empty input, supplementary characters, a 36-character
  token, case mapping, stop words, control whitespace), with the
  implementation `newAttributeFactory` picked and the context's next
  `nextLong()`; `rd`, `MockReaderWrapper` (spoon-feeding and
  `throwExcAfterChar`) and `MockCharFilter` (remainders 0, 2, 7) under the
  tokenizer; `an`, five `MockAnalyzer` configurations over three fields
  (`normalize` and the next draw included); `fl`, every filter (fixed and
  variable payloads, holes, graph, random lookahead, synonyms, lower-casing,
  stop set, cranky, validating, simple payload) with the next draw of the
  filter's own random and of the context; `fx`, the canned streams, the
  payload, bytes and synonym analyzers and `TokenStreamToDot`; `mis`,
  `MockTokenizer` workflow violations with and without checks, the analyzer
  misuses and the assertion messages of `BaseTokenStreamTestCase`
  (`ComparisonFailure` included); `crd`, the strings `checkRandomData` reads
  on the calling thread, its outcome and the next draws, and
  `TestUtil.randomAnalysisString`; `core`, `StandardTokenizer`'s attributes
  after `end()` and the attribute sharing between a tokenizer and its
  filters; `u16`, offsets, final offsets and length limits in UTF-16 units
  over supplementary text (`StandardTokenizer` with maximum token lengths
  255, 5, 2 and 1, `MockTokenizer` with a limit of 3, both plain and behind
  `MockCharFilter`, `StandardAnalyzer` and `MockAnalyzer`, on two corpus
  texts and the inputs of Lucene's `TestStandardAnalyzer`); `fac`, the core
  filters (`LowerCaseFilter`, `StopFilter`, `MockSynonymFilter` over them,
  `CachingTokenFilter` replayed, a `GraphTokenFilter` walk) and `QueryBuilder`
  over a `StandardTokenizer` built with each of the three factories
  `newAttributeFactory` picks; `stdtok`, `StandardTokenizer` (the JFlex
  `StandardTokenizerImpl`) over the inputs of Lucene's `TestStandardAnalyzer`
  (Thai, Lao, Hangul, Japanese, combining marks, numerics, `testMid`, emoji,
  ZWJ, flag, keycap and tag sequences, the default maximum token length) plus
  odd regional indicators and supplementary digits, per maximum token length
  (1, 2, 3, 255) and reader (plain, `MockCharFilter` 0/2/7, the spoon-feed
  reader of `TestStandardAnalyzer` at 1, 2 and 9 chars per read), then
  `setMaxTokenLength` between two streams of one tokenizer and in the middle
  of a stream (`setBufferSize`, whose shrinking fails as Java's does). The
  Rust side is `crates/rucene-test-framework/tests/analysis_mocks_oracle.rs`,
  which replays every scenario through the port's runner and compares the
  rows.
* **`RandomCodec`, `RandomIndexWriter`, `RandomPostingsTester` and `DocHelper`
  (rmp #347):** `org.apache.lucene.tests.index.RandomIndexOracle` writes
  `crates/rucene-test-framework/tests/fixtures/random_*.tsv` and
  `doc_helper.tsv`. Without a runner it sets `LuceneTestCase.liveIWCFlushMode`
  to `EITHER` (reflection) and records: per seed of `OracleSupport.seeds()`,
  `new RandomCodec(new Random(seed)[, avoid])`'s shuffled formats, names,
  parameters, per-field picks, `toString` and next draw (`random_codec.tsv`);
  the point trees it writes flushed and after `forceMerge(1)`
  (`random_codec_points.tsv`) and the files of one document of ten postings
  and ten doc values fields before and after doc values updates
  (`random_codec_files.tsv`); a scripted `RandomIndexWriter` session over
  `RandomCodec`, `SerialMergeScheduler` and `LogDocMergePolicy` (reader
  counts, doc stats, segments, point trees, file list, next draw;
  `random_iw.tsv`); the fields, terms and every posting
  `new RandomPostingsTester(new Random(seed))` generates (`random_postings.tsv`);
  `buildIndex` + `testFields` + `testTerms` over the default codec, `FST50`,
  `BlockTreeOrds` and `Direct` for every index option and payload setting, with
  the tester's next draw (`random_postings_terms.tsv`); and, under
  `RandomizedRunner` (`TestRandomPostingsFull`, `tests.seed` fixed),
  `testFull` over the default codec, `FST50` and `BlockTreeOrds` followed by
  `random().nextLong()` (`random_postings_full.tsv`). The Rust side is
  `crates/rucene-test-framework/tests/random_index_oracle.rs`.
* **The class environment:** `org.apache.lucene.tests.util.ClassEnvOracle`
  writes `crates/rucene-test-framework/tests/fixtures/class_env.tsv`: for 15
  `tests.*` configurations (one child JVM each) and the
  `OracleSupport.seeds()` grid plus sixty seeds of `SplittableRandom(348)`,
  what `TestRuleSetupAndRestoreClassEnv` sets up (codec, similarity, locale,
  time zone, `InfoStream`, flush mode), what `LuceneTestCase`'s hooks set
  (query cache and policy, core count, executor), the order of a suite's own
  rules and hooks inside `LuceneTestCase`'s chains with each scope's draws
  (`TestClassEnvProbe`), the reproduce line and test params of a failing
  suite, the effect of `@SuppressCodecs` and what `after()` restores; and
  `string_helper_ids.tsv`, the first three `StringHelper.randomId()` for fixed
  `tests.seed` values (one child JVM each). The Rust side,
  `crates/rucene-test-framework/tests/class_env_oracle.rs`, runs one child
  process per configuration too.
* **Lucene's own `lucene/test-framework` tests (rmp #359):**
  `org.apache.lucene.tests.util.FrameworkTestsOracle` runs, with `JUnitCore`
  in one JVM, the test classes of `lucene/test-framework/src/test` that
  `crates/rucene-test-framework/tests/` ports (`util`, `index`, `search`,
  `mockfile`; the list is `CLASSES`) and writes
  `crates/rucene-test-framework/tests/fixtures/framework_tests.tsv`: per class
  a `#counts` row (run, failure, ignore and assumption-failure counts) and the
  sorted listener events (`S` started, `F` failure with the exception class
  and the first line of its message, `A` assumption failure with its message,
  `I` ignored; method `null` for a suite-level event). `regenerate.sh`
  compiles those classes from `$LUCENE_SRC`. The Rust side is `assert_framework_outcomes` in
  `crates/rucene-test-framework/tests/oracle_support/mod.rs`, called by
  `lucene_util_tests.rs`, `lucene_index_tests.rs`, `lucene_search_tests.rs`,
  `lucene_search_explanation_tests.rs`, `lucene_store_tests.rs` and
  `mock_file_system_test_case.rs` for each suite they port.
* **The other base suites (rmp #350, #356, #358):**
  `org.apache.lucene.tests.util.BaseSuitesDrawsOracle` runs, as
  `BaseFormatSuitesOracle` does and in its format, one draws class per base
  suite (`Test…Draws`, under `src/org/apache/lucene/util/`,
  `src/org/apache/lucene/tests/store/`, `src/org/apache/lucene/tests/search/`,
  `src/org/apache/lucene/tests/search/similarities/` and
  `src/org/apache/lucene/tests/geo/`, each with the overrides of the Lucene
  class the Rust suite binds) and writes
  `crates/rucene-test-framework/tests/fixtures/base_{sparse_fixed_bit_set,fixed_bit_set,roaring_doc_id_set,sparse_fixed_bit_doc_id_set,directory,chunked_directory,lock_factory,similarity,range_field,geo_point,xy_point}_draws.tsv`,
  read by `base_bit_set_suites.rs`, `base_doc_id_set_suites.rs`,
  `base_directory_suites.rs`, `base_lock_factory_suites.rs`,
  `base_similarity_suites.rs`, `base_range_field_query_suites.rs` and
  `base_geo_point_suites.rs`.
