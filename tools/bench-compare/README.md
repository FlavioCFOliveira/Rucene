# bench-compare

Runs the same Lucene byTask algorithm on the same dataset with **Lucene 10.5.0
(Java)** and **Rucene** (`crates/rucene-benchmark`, bin `benchmark`), and prints
every report block of both runs side by side (rmp #673, #677).

The algorithm is any `.alg` of `crates/rucene-benchmark/tests/conf/`; the
default is `micro-standard.alg`, the default of Lucene's `gradle run`
(`lucene/benchmark/build.gradle`). The dataset is Reuters-21578, obtained as
Lucene's `getReuters` task does.

## Usage

```sh
tools/bench-compare/run.sh            # all: fetch (if missing), lucene, rucene, compare
tools/bench-compare/run.sh fetch      # download + extract the dataset
tools/bench-compare/run.sh addindexes-input   # build the input index of addIndexes.alg (Lucene)
tools/bench-compare/run.sh enwiki-bz2         # make the real .bz2 of the enwiki dump (once)
tools/bench-compare/run.sh reuters-lines      # build work/reuters.lines.txt (Lucene, once)
tools/bench-compare/run.sh input-index ALG    # build the input index of highlighters-*, basicNRT (Lucene, once)
tools/bench-compare/run.sh layout             # link the datasets where the .alg files read them
tools/bench-compare/run.sh lucene     # run Lucene 10.5.0
tools/bench-compare/run.sh rucene     # build (release) and run Rucene
tools/bench-compare/run.sh compare    # print the table of the last two runs
```

### Algorithm parameter

The algorithm is the second argument, or the `ALG` environment variable when
the argument is absent; the `.alg` suffix is optional:

```sh
tools/bench-compare/run.sh all standard            # conf/standard.alg
ALG=facets.alg tools/bench-compare/run.sh lucene   # conf/facets.alg
```

Other environment variables:

| Variable | Default | Effect |
|---|---|---|
| `ALG` | `micro-standard.alg` | algorithm when no second argument is given |
| `OUT_DIR` | `$BENCH_HOME/runs/latest` | where `lucene.out`, `rucene.out` and `compare.txt` go |
| `RUCENE_BUILD` | `1` | `0` skips the release build and runs the existing binary |
| `KILL_CAP` | `900` | wall-clock kill cap per engine run, in seconds |
| `INPUT_CAP` | `3600` | kill cap of the one-off `input-index` build, in seconds |
| `DATASETS` | `$BENCH_HOME/datasets` | where the external datasets were downloaded |
| `KEEP_INDEX` | `0` | `1` keeps the index after a run (it is removed by default) |

Each engine run also writes its process wall-clock seconds to `<engine>.out.wall`.
For an algorithm that writes a line file (`line.file.out`), `<engine>.out.lineout`
holds its size in bytes, line count and SHA-256; the file is then removed, as
is the index (both are re-created by every run).

## Dataset layout

Lucene's `gradle run` uses `lucene/benchmark` as its working directory, and its
download tasks (`gradle/datasets/external-datasets.gradle`) store every
dataset under `work/`. Several `.alg` files still name the older ant layout
(`temp/`, `work/geonames/`, `work/top100k-out/`). Both engines run with the
working directory `$BENCH_HOME`; `layout` (also run before every engine run)
links the files of `$DATASETS` at the paths the `.alg` files read:

| Path under `$BENCH_HOME` | Source (`$DATASETS/...`) | Algorithms |
|---|---|---|
| `conf/` | `$LUCENE_SRC/lucene/benchmark/conf` | `highlighters-*` (`conf/query-terms.txt`), `basicNRT` |
| `temp/enwiki-20070527-pages-articles.xml` | `enwiki-20070527-pages-articles.xml` (`getEnWiki`) | `wikipedia`, `wikipediaOneRound`, `wikipedia-flush-by-RAM`, `extractWikipedia`, `createLineFile` |
| `temp/enwiki-20070527-pages-articles.xml.bz2` | `enwiki-20070527-pages-articles.xml.bz2` (`enwiki-bz2`) | `readContentSource`, `highlighters-*` |
| `work/enwiki.random.lines.txt` | `enwiki.random.lines.txt` (`getEnWikiRandomLines`) | `basicNRT` |
| `work/geonames/allCountries.txt` | `geonames_20130921_randomOrder_allCountries.txt` (`getGeoNames`) | `spatial` |
| `work/top100k-out/top.{de,en,fr,uk}.wikipedia.words.txt` | `top100k/...` (`getTop100kWikiWordFiles`) | `collation` |
| `work/reuters.lines.txt` | built by `reuters-lines` | `indexLineFile` |

Links are file symlinks; a directory that `ContentSource.collectFiles` walks
must not be a symlink (see below).

* **enwiki-bz2** — `getEnWiki` downloads the `.zst` file under the name
  `<name>.bz2` and decompresses it. `StreamUtils.inputStream` chooses the
  BZip2 decoder by file extension, so Lucene fails on that file ("Stream is
  not in the BZip2 format"). This command writes a real bzip2 file of the
  decompressed XML (`bzip2 -9`, one stream: commons-compress'
  `CompressorStreamFactory` does not decompress concatenated streams by
  default), so both engines decompress the same bytes.
* **reuters-lines** — `indexLineFile.alg` reads `work/reuters.lines.txt`,
  which `createLineFile.alg` once produced from Reuters (in 10.5.0 that
  `.alg` reads an enwiki dump at `/x/...`). The file is written once by
  Lucene 10.5.0's `WriteLineDoc` over the 21578 Reuters documents
  (`{ WriteLineDoc } : 21578`: `ReutersContentSource` ignores
  `content.source.forever` and never ends).
* **input-index ALG** — `highlighters-postings` and `highlighters-tv` run
  their `"Populate"` block 0 times and search `<work.dir>/index`;
  `basicNRT` opens an existing index (`OpenIndex` ... `RollbackIndex`).
  The index is built once by Lucene 10.5.0 with the algorithm's own
  properties: for `highlighters-*`, their `"Populate"` block (4 parallel
  threads x 50000 documents of the `.bz2` dump); for `basicNRT`, every
  document of its `docs.file`. It is never wiped by `lucene`/`rucene`.

### Run-time property overrides

Two `.alg` files name paths of their author's machine. The `.alg` is not
edited: the engines run a derived copy, `$OUT_DIR/<alg>`, that holds the
override lines right after the last property line (byTask's `Config` reads
every line up to the last one holding `=` as properties, and a later
assignment wins), so only the overridden keys change:

| Algorithm | Override | Replaces |
|---|---|---|
| `createLineFile` | `docs.file=temp/enwiki-20070527-pages-articles.xml` | `/x/lucene/data/enwiki/enwiki-20110115-pages-articles.xml` (not published) |
| `createLineFile` | `line.file.out=work/enwiki.out.txt` | `/x/tmp/enwiki.out.txt` |
| `basicNRT` | `work.dir=work/wiki.lines` | `/x/lucene/wiki.5M` (index built by `input-index`) |
| `basicNRT` | `docs.file=work/enwiki.random.lines.txt` | `/x/lucene/enwiki-20090306-lines-1k-fixed.txt` (not published) |
| `basicNRT` | `file.query.maker.file=conf/query-terms.txt` | `queries.txt` (not shipped by Lucene; an empty query list fails `AbstractQueryMaker.nextQnum`) |

### Algorithms that never end

`facets.alg` and `tokenize.alg` exhaust (`: *`) a `ReutersContentSource`,
which in Lucene 10.5.0 never throws `NoMoreDataException` and ignores
`content.source.forever` (`ReutersContentSource.getNextDocData`). Both
engines run them until `KILL_CAP`; compare their progress lines.

### compare.py

`compare.py` parses every `------------> Report ...` block (`RepSumByName`,
`RepSumByPrefRound`, `RepSumByNameRound`, `RepSelectByPref`, `RepSumByPref`,
...), whatever its columns, including operation names that hold spaces,
overflow the Operation column or span several lines. It accepts one run per engine
(`compare.py lucene.out rucene.out`) or several
(`compare.py L1 L2 L3 -- R1 R2 R3`); with several, every `rec/s` and
`elapsedSec` cell and the wall-clock total are medians over each engine's
runs. `--tsv FILE` also writes one tab-separated line per row.

It exits with status 2 when the reports differ in shape between any two runs
(report titles, column headers, operations, rounds, run counts, records per
run); such rows are marked `(!)`.

## Requirements

* JDK 25 (`java` on `PATH`, or `JAVA=...`).
* The Lucene 10.5.0 clone at `LUCENE_SRC` (default `/tmp/lucene1050`, tag
  `releases/lucene/10.5.0`): it provides `ExtractReuters.java` and the
  reference `micro-standard.alg`.
* The Lucene 10.5.0 jars and their runtime dependencies in `~/.m2/repository`
  (listed in `run.sh`, as in `tests/sprint17_oracle/mod.rs`).
* `~/.local/bin/rucene-cargo` and the `rucene-tests.slice` systemd user slice.

## What it does

* **fetch** — downloads `reuters21578.tar.gz` (SHA-256 pinned in `run.sh`),
  untars it excluding `*.txt`, and runs Lucene's own
  `build-tools/.../datasets/ExtractReuters.java` unchanged (JDK source
  launcher) into `$BENCH_HOME/work/reuters-out`; checks 21578 files.
* **addindexes-input** — `addIndexes.alg` adds the index at
  `addindexes.input.dir=input/index` (relative to the cwd), which Lucene does
  not ship. This command builds `$BENCH_HOME/input/index` once with Lucene
  10.5.0 from the 21578 Reuters documents (StandardAnalyzer, FSDirectory,
  default codec, `{ AddDoc } : 21578`, CloseIndex); both engines then read the
  same input. `lucene`/`rucene` refuse to run such an algorithm while the input
  is missing.
* **lucene** — `java -Xmx1g -cp <jars> org.apache.lucene.benchmark.byTask.Benchmark <alg>`
  (`gradle run` uses `maxHeapSize` 1G and no other JVM flags).
* **rucene** — `rucene-cargo build --release -j 6 -p rucene-benchmark --bin benchmark`,
  then runs the binary on the same `.alg`.
* Both engines run with the working directory `$BENCH_HOME`, so `work.dir`
  (default `work`), `docs.dir` and the index resolve to the same paths. The
  index and taxonomy directories (`<work.dir>/index`, `<work.dir>/taxo`) are
  removed before each run.
* Algorithms with `docs.dir=reuters21578` (they set `work.dir=data`) read
  `$BENCH_HOME/data/reuters21578`, a directory of hard links to the
  `work/reuters-out` files. A symlink to the directory does not work:
  `ContentSource.collectFiles` walks with `Files.walkFileTree`, which does not
  follow links, so both engines fail with "Is a directory". They run one after the
  other, each in a memory-capped scope with a `timeout` kill cap
  (`KILL_CAP`, default 900 s).
* The script fails if the `.alg` differs from Lucene's
  `lucene/benchmark/conf/<alg>`.

## hunspell-load.sh

Loads a Hunspell dictionary with two builds of the `benchmark` executable and
compares them (rmp #751). byTask loads the dictionary of an `AnalyzerFactory`
while it parses the algorithm, which no report covers, so the script times whole
processes that declare `LOADS` factories and subtracts the start-up time.

```sh
# one binary per commit; line tables name the inlined frames for `allocs`
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only rucene-cargo build --release -j 6 -p rucene-benchmark --bin benchmark
tools/bench-compare/hunspell-load.sh time   BASE_BIN HEAD_BIN   # Q1, median, Q3 per load
tools/bench-compare/hunspell-load.sh allocs BASE_BIN HEAD_BIN   # heap allocations (heaptrack)
```

`time` runs both builds interleaved, `RUNS` (15) times after a discarded round,
with `LOADS` (20) loads each. `allocs` counts the calls to allocation functions
of one load, per dictionary line and below `unescape_entry`. `DICT` (default
`/usr/share/hunspell/en_US.dic`) and `AFF` choose the dictionary; the logs go to
`OUT_DIR` (default `$BENCH_HOME/runs/hunspell-load`).

## Locations (outside git)

| Variable | Default |
|---|---|
| `BENCH_HOME` | `/data/dev/github.com/FlavioCFOliveira/.rucene-perf/bench-compare` |
| `CARGO_TARGET_DIR` | `/data/dev/github.com/FlavioCFOliveira/.rucene-dev-target` |
| `TMPDIR_BENCH` | `/data/dev/github.com/FlavioCFOliveira/.rucene-test-tmp/bench-compare` |

Run logs: `$OUT_DIR/{lucene,rucene}.out` (default `$BENCH_HOME/runs/latest`),
table: `$OUT_DIR/compare.txt`.
