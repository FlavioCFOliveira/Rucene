#!/usr/bin/env bash
# Comparative byTask benchmark: Lucene 10.6.1 (Java) vs Rucene on Reuters-21578.
#
# Runs one byTask algorithm of conf/ (default micro-standard.alg, the default
# of Lucene's `gradle run`) with both engines on the same dataset and prints
# every report block side by side. See README.md.
#
# Usage: tools/bench-compare/run.sh [fetch|addindexes-input|enwiki-bz2|reuters-lines|input-index|prepare|lucene|rucene|compare|all] [ALG]
#        tools/bench-compare/run.sh suite [ALG...]
#        tools/bench-compare/run.sh table
#   (default: all; ALG defaults to $ALG, then micro-standard.alg; the ".alg"
#   suffix is optional)
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
TOOL="$REPO/tools/bench-compare"

# The Lucene release Rucene is compared with: the jars, the tag of the clone
# and the stamp of every input Lucene builds (see check_stamp).
LUCENE_VERSION=10.6.1
LUCENE_TAG="releases/lucene/$LUCENE_VERSION"

BENCH_HOME="${BENCH_HOME:-/data/dev/github.com/FlavioCFOliveira/.rucene-perf/bench-compare}"
LUCENE_SRC="${LUCENE_SRC:-/tmp/lucene1061}"
CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/data/dev/github.com/FlavioCFOliveira/.rucene-dev-target}"
TMPDIR="${TMPDIR_BENCH:-/data/dev/github.com/FlavioCFOliveira/.rucene-test-tmp/bench-compare}"
RUCENE_CARGO="${RUCENE_CARGO:-$HOME/.local/bin/rucene-cargo}"
M2="${M2:-$HOME/.m2/repository}"
KILL_CAP="${KILL_CAP:-900}"
JAVA="${JAVA:-java}"
export CARGO_TARGET_DIR TMPDIR

ALG_NAME="${2:-${ALG:-micro-standard.alg}}"
[[ "$ALG_NAME" == *.alg ]] || ALG_NAME="$ALG_NAME.alg"
ALG="$REPO/crates/rucene-benchmark/tests/conf/$ALG_NAME"
WORK="$BENCH_HOME/work"            # where the dataset is extracted
RUNS="$BENCH_HOME/runs"
OUT_DIR="${OUT_DIR:-$RUNS/latest}" # run logs and the comparison table
RUCENE_BUILD="${RUCENE_BUILD:-1}"  # 0: run the existing release binary

DATASETS="${DATASETS:-$BENCH_HOME/datasets}"  # downloaded external datasets
RUCENE_BIN="${RUCENE_BIN:-$CARGO_TARGET_DIR/release/benchmark}"
SUITE_DIR="${SUITE_DIR:-$RUNS/suite-$LUCENE_VERSION}"  # one run directory per algorithm
REFERENCE="$TOOL/reference-10.5.0.tsv"  # previous comparison; its algorithms are the suite
INPUT_CAP="${INPUT_CAP:-3600}"     # kill cap of the one-off input builds (s)

# Run-time property overrides, for the algorithms whose .alg names absolute
# paths of its author's machine (/x/...) or a file Lucene does not ship. The
# .alg stays Lucene's; the engines run a derived copy (see derive_alg).
ALG_OVERRIDES=()
case "$ALG_NAME" in
  createLineFile.alg)
    # /x/lucene/data/enwiki/enwiki-20110115-pages-articles.xml is not
    # published by Lucene; the enwiki dump of getEnWiki is used instead.
    ALG_OVERRIDES=(
      "docs.file=temp/enwiki-20070527-pages-articles.xml"
      "line.file.out=work/enwiki.out.txt"
    ) ;;
  basicNRT.alg)
    # work.dir /x/lucene/wiki.5M (an existing index) -> work/wiki.lines, built
    # by 'input-index'; docs /x/lucene/enwiki-20090306-lines-1k-fixed.txt ->
    # getEnWikiRandomLines' file; queries.txt (not shipped by Lucene) ->
    # Lucene's conf/query-terms.txt.
    ALG_OVERRIDES=(
      "work.dir=work/wiki.lines"
      "docs.file=work/enwiki.random.lines.txt"
      "file.query.maker.file=conf/query-terms.txt"
    ) ;;
esac

# The .alg the engines run: Lucene's, or, with overrides, a copy holding the
# override lines right after the last property line. byTask's Config reads
# every line up to the last one holding '=' as properties (Config.java:66-101)
# and a later assignment wins, so only the overridden keys change.
RUN_ALG="$ALG"
if [[ ${#ALG_OVERRIDES[@]} -gt 0 ]]; then
  RUN_ALG="$OUT_DIR/$ALG_NAME"
  mkdir -p "$OUT_DIR"
  last="$(awk 'index($0, "=") > 1 {n = NR} END {print n + 0}' "$ALG")"
  {
    head -n "$last" "$ALG"
    echo "# --- bench-compare run-time overrides (tools/bench-compare/run.sh) ---"
    printf '%s\n' "${ALG_OVERRIDES[@]}"
    tail -n "+$((last + 1))" "$ALG"
  } >"$RUN_ALG"
fi

# Last assignment of a property in the run .alg (byTask Config: a later line
# wins), or the given default.
alg_prop() {
  local v
  v="$(sed -n "s/^[[:space:]]*$1[[:space:]]*=[[:space:]]*//p" "$RUN_ALG" | tail -1 | sed 's/[[:space:]]*$//')"
  echo "${v:-$2}"
}
# work.dir (PerfRunData, default "work"), relative to the cwd $BENCH_HOME.
ALG_WORK="$BENCH_HOME/$(alg_prop 'work\.dir' work)"

# Algorithms that read an index they do not build (highlighters-*: their
# "Populate" runs 0 times; basicNRT: OpenIndex ... RollbackIndex). The index
# is built once by Lucene ('input-index') and never wiped.
case "$ALG_NAME" in
  highlighters-postings.alg|highlighters-tv.alg|basicNRT.alg) INPUT_INDEX=1 ;;
  *) INPUT_INDEX=0 ;;
esac

# getReuters (lucene/benchmark/build.gradle:147-159, 200-206).
REUTERS_URL="https://kdd.ics.uci.edu/databases/reuters21578/reuters21578.tar.gz"
REUTERS_TGZ="$WORK/reuters21578.tar.gz"
# SHA-256 of the archive as downloaded for rmp #673 (2026-11-24). Lucene's
# task checks no digest; this pin only makes a changed upstream file visible.
REUTERS_SHA256="${REUTERS_SHA256:-3bae43c9b14e387f76a61b6d82bf98a4fb5d3ef99ef7e7075ff2ccbcf59f9d30}"
REUTERS_OUT="$WORK/reuters-out"
EXPECTED_DOCS=21578

# The runtime class path of `:lucene:benchmark:run` (lucene/benchmark/build.gradle):
# the module, its Lucene modules and third-party dependencies as the 10.6.1 POMs
# declare them (same jars as Module::Benchmark in tests/sprint17_oracle/mod.rs,
# without the test framework).
JARS=(
  org/apache/lucene/lucene-core/$LUCENE_VERSION/lucene-core-$LUCENE_VERSION.jar
  org/apache/lucene/lucene-benchmark/$LUCENE_VERSION/lucene-benchmark-$LUCENE_VERSION.jar
  org/apache/lucene/lucene-analysis-common/$LUCENE_VERSION/lucene-analysis-common-$LUCENE_VERSION.jar
  org/apache/lucene/lucene-facet/$LUCENE_VERSION/lucene-facet-$LUCENE_VERSION.jar
  org/apache/lucene/lucene-highlighter/$LUCENE_VERSION/lucene-highlighter-$LUCENE_VERSION.jar
  org/apache/lucene/lucene-memory/$LUCENE_VERSION/lucene-memory-$LUCENE_VERSION.jar
  org/apache/lucene/lucene-queries/$LUCENE_VERSION/lucene-queries-$LUCENE_VERSION.jar
  org/apache/lucene/lucene-queryparser/$LUCENE_VERSION/lucene-queryparser-$LUCENE_VERSION.jar
  org/apache/lucene/lucene-spatial-extras/$LUCENE_VERSION/lucene-spatial-extras-$LUCENE_VERSION.jar
  org/apache/lucene/lucene-spatial3d/$LUCENE_VERSION/lucene-spatial3d-$LUCENE_VERSION.jar
  org/locationtech/spatial4j/spatial4j/0.8/spatial4j-0.8.jar
  io/sgr/s2-geometry-library-java/1.0.0/s2-geometry-library-java-1.0.0.jar
  org/apache/commons/commons-compress/1.19/commons-compress-1.19.jar
  com/ibm/icu/icu4j/77.1/icu4j-77.1.jar
  org/apache/lucene/lucene-analysis-icu/$LUCENE_VERSION/lucene-analysis-icu-$LUCENE_VERSION.jar
  net/sourceforge/nekohtml/nekohtml/1.9.17/nekohtml-1.9.17.jar
  xerces/xercesImpl/2.12.2/xercesImpl-2.12.2.jar
)

# JDK 24+ lowered the JAXP entity limits (jdk.xml.maxGeneralEntitySizeLimit
# and jdk.xml.totalEntitySizeLimit 100000, jdk.xml.entityExpansionLimit 2500,
# $JAVA_HOME/conf/jaxp.properties). On JDK 25, EnwikiContentSource's SAX parser
# thread dies with JAXP00010003 at line 195579 of the enwiki dump (after 1079
# documents) and the source then ends, so Lucene would run a different
# workload. Zero means no limit (the javadoc of these properties); Rucene's
# SAX parser (src/jdk/sax.rs) applies no such limits.
JAXP_LIMITS=(
  -Djdk.xml.entityExpansionLimit=0
  -Djdk.xml.totalEntitySizeLimit=0
  -Djdk.xml.maxGeneralEntitySizeLimit=0
)

die() { echo "bench-compare: $*" >&2; exit 1; }

# Memory-capped scope with a wall-clock kill cap.
capped() {
  systemd-run --user --scope -q --collect --slice=rucene-tests.slice \
    -p MemorySwapMax=0 -- timeout "$KILL_CAP" "$@"
}

# What Lucene writes (inputs, run logs) carries the version that wrote it in
# <path>.lucene-version, stamped only after the writer succeeded. Every reader
# checks the stamp, so output of another Lucene, or of an interrupted build,
# is refused and never reused silently.
stamp() { echo "$LUCENE_VERSION" >"$1.lucene-version"; }
check_stamp() { # <path> <command that builds it>
  local v
  v="$(cat "$1.lucene-version" 2>/dev/null || true)"
  [[ "$v" == "$LUCENE_VERSION" ]] \
    || die "$1 was not completed by Lucene $LUCENE_VERSION (stamp: ${v:-none}); remove it and run '$0 $2'"
}

check_lucene_src() {
  [[ -d "$LUCENE_SRC/.git" ]] || die "Lucene $LUCENE_VERSION clone not found at $LUCENE_SRC (git clone --branch $LUCENE_TAG --single-branch https://github.com/apache/lucene.git $LUCENE_SRC)"
  local tag
  tag="$(git -C "$LUCENE_SRC" describe --tags --exact-match 2>/dev/null || true)"
  [[ "$tag" == "$LUCENE_TAG" ]] || die "$LUCENE_SRC is not at tag $LUCENE_TAG (found: ${tag:-none})"
}

check_alg() {
  check_lucene_src
  cmp -s "$ALG" "$LUCENE_SRC/lucene/benchmark/conf/$ALG_NAME" \
    || die "$ALG differs from Lucene's lucene/benchmark/conf/$ALG_NAME"
}

cmd_fetch() {
  check_lucene_src
  mkdir -p "$WORK" "$TMPDIR"
  # Download (overwrite false: an existing archive is kept).
  if [[ ! -f "$REUTERS_TGZ" ]]; then
    echo "Downloading $REUTERS_URL ..."
    curl -fsSL --retry 3 -o "$REUTERS_TGZ.part" "$REUTERS_URL"
    mv "$REUTERS_TGZ.part" "$REUTERS_TGZ"
  fi
  local sha
  sha="$(sha256sum "$REUTERS_TGZ" | cut -d' ' -f1)"
  echo "reuters21578.tar.gz sha256 $sha"
  if [[ "$sha" != "$REUTERS_SHA256" ]]; then
    die "archive SHA-256 $sha differs from the pinned $REUTERS_SHA256 (override with REUTERS_SHA256=...)"
  fi

  # Decompress, excluding *.txt, into a fresh untar directory (project.sync).
  local untar="$TMPDIR/reuters-untar"
  rm -rf "$untar"
  mkdir -p "$untar"
  tar -xzf "$REUTERS_TGZ" -C "$untar" --exclude='*.txt' --no-same-owner

  # ext.dst.deleteDir(); buildinfra.extractReuters(untar, dst), which is
  # ExtractReuters.main({untar, dst}). Lucene's own source, run unchanged by
  # the JDK source launcher.
  rm -rf "$REUTERS_OUT" "$REUTERS_OUT-tmp"
  echo "Extracting into $REUTERS_OUT ..."
  capped "$JAVA" -Djava.io.tmpdir="$TMPDIR" \
    "$LUCENE_SRC/build-tools/build-infra/src/main/java/org/apache/lucene/gradle/datasets/ExtractReuters.java" \
    "$untar" "$REUTERS_OUT"
  rm -rf "$untar"

  local n
  n="$(find "$REUTERS_OUT" -maxdepth 1 -type f -name '*.txt' | wc -l)"
  echo "reuters-out: $n files"
  [[ "$n" -eq "$EXPECTED_DOCS" ]] || die "expected $EXPECTED_DOCS extracted documents, found $n"
}

# Links the downloaded datasets where the .alg files read them, relative to
# the cwd $BENCH_HOME (gradle's `run` uses lucene/benchmark as cwd and
# build.gradle's dataDir "work"; the older algs still name the ant
# layout temp/ and work/geonames, work/top100k-out). File symlinks are
# followed by both engines (unlike a linked directory walked by collectFiles).
link_dataset() { # <source in $DATASETS> <link relative to $BENCH_HOME>
  local src="$DATASETS/$1" dst="$BENCH_HOME/$2"
  [[ -e "$src" ]] || return 0
  mkdir -p "$(dirname "$dst")"
  ln -sfn "$src" "$dst"
}
cmd_layout() {
  local w
  # conf/query-terms.txt etc. resolve against the cwd, as under gradle.
  ln -sfn "$LUCENE_SRC/lucene/benchmark/conf" "$BENCH_HOME/conf"
  link_dataset enwiki-20070527-pages-articles.xml temp/enwiki-20070527-pages-articles.xml
  link_dataset enwiki-20070527-pages-articles.xml.bz2 temp/enwiki-20070527-pages-articles.xml.bz2
  link_dataset enwiki.random.lines.txt work/enwiki.random.lines.txt
  link_dataset geonames_20130921_randomOrder_allCountries.txt work/geonames/allCountries.txt
  for w in de en fr uk; do
    link_dataset "top100k/top.$w.wikipedia.words.txt" "work/top100k-out/top.$w.wikipedia.words.txt"
  done
}

# enwiki-20070527-pages-articles.xml.bz2: getEnWiki stores the .zst download
# under the name <name>.bz2 and decompresses it, but StreamUtils picks the
# BZip2 decoder by extension ("Stream is not in the BZip2 format" on the zstd
# file). A real bzip2 file of the decompressed XML is made once, as a single
# stream: commons-compress' CompressorStreamFactory does not decompress
# concatenated streams by default.
cmd_enwiki_bz2() {
  local xml="$DATASETS/enwiki-20070527-pages-articles.xml"
  [[ -f "$xml" ]] || die "missing $xml"
  [[ ! -e "$xml.bz2" ]] || die "$xml.bz2 exists; remove it to rebuild"
  bzip2 -9 -c "$xml" >"$xml.bz2.part"
  mv "$xml.bz2.part" "$xml.bz2"
}

# work/reuters.lines.txt (indexLineFile.alg): built once by Lucene's
# WriteLineDoc from the 21578 Reuters documents, as createLineFile.alg
# describes. ReutersContentSource never ends (it ignores
# content.source.forever), so the count is bounded to one pass.
REUTERS_LINES="$WORK/reuters.lines.txt"
cmd_reuters_lines() {
  check_lucene_src
  [[ -d "$REUTERS_OUT" ]] || die "dataset missing: run '$0 fetch' first"
  [[ ! -e "$REUTERS_LINES" ]] || die "$REUTERS_LINES exists; remove it to rebuild"
  rm -f "$REUTERS_LINES.lucene-version"
  mkdir -p "$TMPDIR" "$(run_dir)"
  local alg="$TMPDIR/reuters-lines.alg"
  cat >"$alg" <<ALG
content.source=org.apache.lucene.benchmark.byTask.feeds.ReutersContentSource
docs.dir=$REUTERS_OUT
line.file.out=$REUTERS_LINES.part
content.source.forever=false
{ WriteLineDoc } : $EXPECTED_DOCS
ALG
  local out
  out="$(run_dir)/reuters-lines.out"
  echo "Building $REUTERS_LINES with Lucene $LUCENE_VERSION -> $out"
  timed_run "$out" "$JAVA" -Xmx1g "${JAXP_LIMITS[@]}" -Djava.io.tmpdir="$TMPDIR" -cp "$(lucene_cp)" \
    org.apache.lucene.benchmark.byTask.Benchmark "$alg" \
    || { tail -20 "$out" >&2; die "line file build failed (log: $out)"; }
  mv "$REUTERS_LINES.part" "$REUTERS_LINES"
  stamp "$REUTERS_LINES"
  cp "$alg" "$(run_dir)/reuters-lines.alg"
}

# Input index of the INPUT_INDEX algorithms, at <work.dir>/index, built once
# by Lucene with the algorithm's own properties: highlighters-*: their
# own "Populate" block (4 parallel x 50000 docs from the .bz2 dump);
# basicNRT: every document of its docs.file (its wiki.5M index is not
# published; content.source.forever=false ends the pass).
cmd_input_index() {
  check_alg
  [[ "$INPUT_INDEX" == 1 ]] || die "$ALG_NAME reads no input index"
  check_dataset
  [[ ! -e "$ALG_WORK/index" ]] || die "$ALG_WORK/index exists; remove it to rebuild"
  rm -f "$ALG_WORK/index.lucene-version"
  mkdir -p "$TMPDIR" "$(run_dir)"
  local alg="$(run_dir)/input-index.alg" last
  last="$(awk 'index($0, "=") > 1 {n = NR} END {print n + 0}' "$RUN_ALG")"
  {
    head -n "$last" "$RUN_ALG"
    case "$ALG_NAME" in
      basicNRT.alg) printf '%s\n' 'ResetSystemErase' 'CreateIndex' '{ "MAddDocs" AddDoc } : *' 'CloseIndex' ;;
      *) printf '%s\n' 'ResetSystemErase' '{ "Populate"' '  CreateIndex' \
           '  [{ "MAddDocs" AddDoc > : 50000] : 4' '  CloseIndex' '}' ;;
    esac
    echo 'RepSumByName'
  } >"$alg"
  local out
  out="$(run_dir)/input-index.out"
  echo "Building $ALG_WORK/index with Lucene $LUCENE_VERSION -> $out"
  KILL_CAP="$INPUT_CAP" timed_run "$out" "$JAVA" -Xmx1g "${JAXP_LIMITS[@]}" -Djava.io.tmpdir="$TMPDIR" -cp "$(lucene_cp)" \
    org.apache.lucene.benchmark.byTask.Benchmark "$alg" \
    || { tail -20 "$out" >&2; die "input index build failed (log: $out)"; }
  stamp "$ALG_WORK/index"
}

check_dataset() {
  [[ -d "$REUTERS_OUT" ]] || die "dataset missing: run '$0 fetch' first"
  check_addindexes_input
  cmd_layout
  # Relative dataset files the run .alg reads.
  local f
  for f in $(sed -n -e 's/^[[:space:]]*\(docs\.file\|query\.file\)[[:space:]]*=[[:space:]]*//p' \
               -e 's/.*SetProp(docs\.file,\([^)]*\)).*/\1/p' "$RUN_ALG" | sed 's/[[:space:]]*$//' | sort -u); do
    [[ "$f" == /* || -e "$BENCH_HOME/$f" ]] || case "$f" in
      work/reuters.lines.txt) die "missing $f: run '$0 reuters-lines' first" ;;
      *.bz2) die "missing $f: run '$0 enwiki-bz2' first" ;;
      *) die "missing dataset $BENCH_HOME/$f (expected under $DATASETS)" ;;
    esac
    [[ "$f" != work/reuters.lines.txt ]] || check_stamp "$REUTERS_LINES" reuters-lines
  done
  # Algorithms with docs.dir=reuters21578 (resolved against work.dir, as
  # ReutersContentSource does) read the same extracted reuters-out. A symlink
  # to the directory does not work: ContentSource.collectFiles walks with
  # Files.walkFileTree, which does not follow links, and then opens the link
  # itself ("Is a directory", both engines). The directory is therefore a real
  # one holding hard links to the same files (same inodes, same bytes).
  if [[ "$(alg_prop 'docs\.dir' reuters-out)" == reuters21578 ]]; then
    local dir="$ALG_WORK/reuters21578"
    [[ ! -L "$dir" ]] || die "$dir is a symlink; remove it (see check_dataset)"
    if [[ ! -d "$dir" ]]; then
      mkdir -p "$ALG_WORK"
      rm -rf "$dir.part"
      cp -al "$REUTERS_OUT" "$dir.part"
      mv "$dir.part" "$dir"
    fi
    local n
    n="$(find "$dir" -maxdepth 1 -type f -name '*.txt' -links +1 | wc -l)"
    [[ "$n" -eq "$EXPECTED_DOCS" ]] \
      || die "$dir holds $n hard-linked documents, expected $EXPECTED_DOCS"
  fi
}

check_input_index() {
  if [[ "$INPUT_INDEX" == 1 ]]; then
    [[ -d "$ALG_WORK/index" ]] || die "input index $ALG_WORK/index missing: run '$0 input-index $ALG_NAME' first"
    check_stamp "$ALG_WORK/index" "input-index $ALG_NAME"
  fi
}

# Index and taxonomy directories of PerfRunData (work.dir/index, work.dir/taxo),
# removed before each run.
wipe_index() {
  [[ "$INPUT_INDEX" == 1 ]] || rm -rf "$ALG_WORK/index" "$ALG_WORK/taxo"
}

# After an engine run: records size and SHA-256 of the line file the
# algorithm wrote (line.file.out, relative to the cwd) in <log>.lineout, then
# removes it and the index (disk: an enwiki line file is ~10 GB).
post_run() { # <log>
  local lf
  lf="$(alg_prop 'line\.file\.out' '')"
  if [[ -n "$lf" ]]; then
    [[ "$lf" == /* ]] || lf="$BENCH_HOME/$lf"
    if [[ -f "$lf" ]]; then
      echo "$(stat -c %s "$lf") $(wc -l <"$lf") $(sha256sum "$lf" | cut -d' ' -f1)" >"$1.lineout"
      rm -f "$lf"
    fi
  fi
  [[ "${KEEP_INDEX:-0}" == 1 ]] || wipe_index
}

run_dir() {
  mkdir -p "$OUT_DIR"
  echo "$OUT_DIR"
}

# Runs "$@" in the capped scope from $BENCH_HOME, output to $1's log; writes
# the process wall-clock seconds to <log>.wall.
timed_run() {
  local out="$1"; shift
  local t0 t1 rc=0
  t0="$(date +%s.%N)"
  (cd "$BENCH_HOME" && capped "$@") >"$out" 2>&1 || rc=$?
  t1="$(date +%s.%N)"
  echo "$t0 $t1" | LC_ALL=C awk '{printf "%.3f\n", $2 - $1}' >"$out.wall"
  return "$rc"
}

lucene_cp() {
  local cp="" jar
  for jar in "${JARS[@]}"; do
    [[ -f "$M2/$jar" ]] || die "missing jar $M2/$jar"
    cp="${cp:+$cp:}$M2/$jar"
  done
  echo "$cp"
}

# Input index of addIndexes.alg (addindexes.input.dir=input/index, opened by
# AddIndexesTask relative to the cwd). Lucene ships none: it is built once,
# by Lucene, from the 21578 Reuters documents (StandardAnalyzer,
# FSDirectory and the default codec, as addIndexes.alg configures its target),
# and then read by both engines.
ADDINDEXES_INPUT="$BENCH_HOME/input/index"
cmd_addindexes_input() {
  check_lucene_src
  [[ -d "$REUTERS_OUT" ]] || die "dataset missing: run '$0 fetch' first"
  [[ ! -e "$ADDINDEXES_INPUT" ]] || die "$ADDINDEXES_INPUT exists; remove it to rebuild"
  rm -f "$ADDINDEXES_INPUT.lucene-version"
  mkdir -p "$TMPDIR" "$(run_dir)"
  local alg="$TMPDIR/addIndexes-input.alg"
  cat >"$alg" <<ALG
analyzer=org.apache.lucene.analysis.standard.StandardAnalyzer
directory=FSDirectory
work.dir=$BENCH_HOME/input
docs.dir=$REUTERS_OUT
content.source=org.apache.lucene.benchmark.byTask.feeds.ReutersContentSource
ResetSystemErase
CreateIndex
{ AddDoc } : $EXPECTED_DOCS
CloseIndex
OpenReader
CloseReader
RepSumByName
ALG
  local out
  out="$(run_dir)/addindexes-input.out"
  echo "Building $ADDINDEXES_INPUT with Lucene $LUCENE_VERSION -> $out"
  timed_run "$out" "$JAVA" -Xmx1g "${JAXP_LIMITS[@]}" -Djava.io.tmpdir="$TMPDIR" -cp "$(lucene_cp)" \
    org.apache.lucene.benchmark.byTask.Benchmark "$alg" \
    || { tail -20 "$out" >&2; die "input index build failed (log: $out)"; }
  stamp "$ADDINDEXES_INPUT"
  cp "$alg" "$(run_dir)/addIndexes-input.alg"
}

check_addindexes_input() {
  if [[ -n "$(alg_prop 'addindexes\.input\.dir' '')" ]]; then
    [[ -d "$BENCH_HOME/$(alg_prop 'addindexes\.input\.dir' '')" ]] \
      || die "addIndexes input index missing: run '$0 addindexes-input' first"
    check_stamp "$BENCH_HOME/$(alg_prop 'addindexes\.input\.dir' '')" addindexes-input
  fi
}

cmd_lucene() {
  check_alg
  check_dataset
  check_input_index
  local cp
  cp="$(lucene_cp)"
  local out
  out="$(run_dir)/lucene.out"
  rm -f "$out" "$out".*
  wipe_index
  echo "Running Lucene $LUCENE_VERSION ($("$JAVA" -version 2>&1 | head -1)) on $ALG_NAME -> $out"
  local rc=0
  timed_run "$out" "$JAVA" -Xmx1g "${JAXP_LIMITS[@]}" -Djava.io.tmpdir="$TMPDIR" -cp "$cp" \
    org.apache.lucene.benchmark.byTask.Benchmark "$RUN_ALG" || rc=$?
  post_run "$out"
  [[ "$rc" == 0 ]] || { tail -20 "$out" >&2; die "Lucene run failed, status $rc (log: $out)"; }
  stamp "$out"
}

cmd_rucene() {
  check_alg
  check_dataset
  check_input_index
  mkdir -p "$TMPDIR"
  if [[ "$RUCENE_BUILD" != 0 ]]; then
    echo "Building rucene-benchmark (release) ..."
    (cd "$REPO" && "$RUCENE_CARGO" build --release -j 6 -p rucene-benchmark --bin benchmark)
  fi
  local bin="$RUCENE_BIN"
  [[ -x "$bin" ]] || die "missing $bin (run with RUCENE_BUILD=1)"
  local out
  out="$(run_dir)/rucene.out"
  rm -f "$out" "$out".*
  wipe_index
  echo "Running Rucene ($bin) on $ALG_NAME -> $out"
  local rc=0
  timed_run "$out" "$bin" "$RUN_ALG" || rc=$?
  post_run "$out"
  [[ "$rc" == 0 ]] || { tail -20 "$out" >&2; die "Rucene run failed, status $rc (log: $out)"; }
  touch "$out.ok"
}

cmd_compare() {
  local d="$OUT_DIR"
  [[ -f "$d/lucene.out" && -f "$d/rucene.out" ]] || die "run '$0 lucene' and '$0 rucene' first"
  check_stamp "$d/lucene.out" "lucene $ALG_NAME"
  python3 -I "$TOOL/compare.py" "$d/lucene.out" "$d/rucene.out" | tee "$d/compare.txt"
}

# Builds the inputs of the algorithm that are missing and checks all of them.
# An input of another Lucene version is refused, not deleted.
cmd_prepare() {
  check_alg
  lucene_cp >/dev/null
  [[ -d "$REUTERS_OUT" ]] || cmd_fetch
  if [[ -n "$(alg_prop 'addindexes\.input\.dir' '')" && ! -e "$ADDINDEXES_INPUT" ]]; then
    cmd_addindexes_input
  fi
  if [[ "$(alg_prop 'docs\.file' '')" == work/reuters.lines.txt && ! -e "$REUTERS_LINES" ]]; then
    cmd_reuters_lines
  fi
  check_dataset
  if [[ "$INPUT_INDEX" == 1 && ! -e "$ALG_WORK/index" ]]; then
    cmd_input_index
  fi
  check_input_index
}

# The whole comparison: every algorithm of $REFERENCE (or those given), one
# run per engine, each in $SUITE_DIR/<algorithm>. Every input is prepared
# before the first measurement. The engines run from a private copy of the
# binary, so that another build in $CARGO_TARGET_DIR cannot replace it midway.
cmd_suite() {
  local algs=("$@") a d failed=()
  if [[ ${#algs[@]} -eq 0 ]]; then
    mapfile -t algs < <(grep -v '^#' "$REFERENCE" | tail -n +2 | cut -f1)
  fi
  algs=("${algs[@]%.alg}")
  for a in "${algs[@]}"; do
    OUT_DIR="$SUITE_DIR/$a" "$0" prepare "$a" || die "inputs of $a are not ready"
  done
  echo "Building rucene-benchmark (release) ..."
  (cd "$REPO" && "$RUCENE_CARGO" build --release -j 6 -p rucene-benchmark --bin benchmark)
  local commit
  commit="$(git -C "$REPO" describe --always --dirty --exclude='*')"
  cp "$CARGO_TARGET_DIR/release/benchmark" "$SUITE_DIR/benchmark"
  export RUCENE_BUILD=0 RUCENE_BIN="$SUITE_DIR/benchmark"
  for a in "${algs[@]}"; do
    d="$SUITE_DIR/$a"
    mkdir -p "$d"
    rm -f "$d"/lucene.out* "$d"/rucene.out* "$d/compare.txt" "$d/rucene.commit"
    echo "$commit" >"$d/rucene.commit"
    if OUT_DIR="$d" "$0" lucene "$a" && OUT_DIR="$d" "$0" rucene "$a"; then
      # Non-zero when the reports differ in shape or the algorithm prints
      # none; the table notes it.
      OUT_DIR="$d" "$0" compare "$a" >/dev/null || true
    else
      failed+=("$a")
    fi
  done
  cmd_table || true  # non-zero when an algorithm is not measured
  [[ ${#failed[@]} -eq 0 ]] || die "failed: ${failed[*]}"
}

cmd_table() {
  python3 -I "$TOOL/suite_table.py" "$LUCENE_VERSION" "$SUITE_DIR" "$REFERENCE" | tee "$SUITE_DIR/table.md"
}

case "${1:-all}" in
  suite) shift; cmd_suite "$@" ;;
  table) cmd_table ;;
  prepare) cmd_prepare ;;
  fetch) cmd_fetch ;;
  addindexes-input) cmd_addindexes_input ;;
  enwiki-bz2) cmd_enwiki_bz2 ;;
  reuters-lines) cmd_reuters_lines ;;
  input-index) cmd_input_index ;;
  layout) cmd_layout ;;
  lucene) cmd_lucene ;;
  rucene) cmd_rucene ;;
  compare) cmd_compare ;;
  all)
    [[ -d "$REUTERS_OUT" ]] || cmd_fetch
    cmd_lucene
    cmd_rucene
    cmd_compare
    ;;
  *) die "usage: $0 [fetch|addindexes-input|enwiki-bz2|reuters-lines|input-index|layout|prepare|lucene|rucene|compare|all] [ALG] | suite [ALG...] | table" ;;
esac
