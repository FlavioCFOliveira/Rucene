#!/usr/bin/env bash
# Hunspell dictionary load of two Rucene builds: wall-clock time and heap
# allocations (rmp #751). See README.md, "hunspell-load.sh".
#
# byTask's AnalyzerFactoryTask loads the dictionary while the algorithm is
# parsed (AnalyzerFactoryTask.java:437-444), which no report covers. The script
# therefore writes an algorithm that only declares LOADS analyzer factories with
# a HunspellStemFilter each, and times the whole process. A second algorithm,
# without the filters, gives the start-up time to subtract.
#
# Usage: tools/bench-compare/hunspell-load.sh time|allocs BASE_BIN HEAD_BIN
#   BASE_BIN, HEAD_BIN  the `benchmark` binaries of the two commits
# Environment: LOADS (time: 20, allocs: 1), RUNS (15), DICT (en_US.dic), AFF,
#   OUT_DIR, KILL_CAP (900 s per process).
set -euo pipefail
export LC_ALL=C

die() { echo "hunspell-load: $*" >&2; exit 1; }

[[ $# -eq 3 ]] || die "usage: $0 time|allocs BASE_BIN HEAD_BIN"
MODE="$1"
[[ -x "$2" && -x "$3" ]] || die "both binaries must exist"
BASE_BIN="$(realpath "$2")"
HEAD_BIN="$(realpath "$3")"

DICT="${DICT:-/usr/share/hunspell/en_US.dic}"
AFF="${AFF:-${DICT%.dic}.aff}"
OUT_DIR="${OUT_DIR:-/data/dev/github.com/FlavioCFOliveira/.rucene-perf/bench-compare/runs/hunspell-load}"
KILL_CAP="${KILL_CAP:-900}"
RUNS="${RUNS:-15}"
[[ -f "$DICT" && -f "$AFF" ]] || die "missing $DICT or $AFF"

# The dictionary is read below work.dir, by FilesystemResourceLoader.
mkdir -p "$OUT_DIR/work"
cp "$DICT" "$OUT_DIR/work/bench.dic"
cp "$AFF" "$OUT_DIR/work/bench.aff"

write_alg() { # <file> <loads> <filter>
  {
    echo "work.dir=$OUT_DIR/work"
    for ((i = 0; i < $2; i++)); do
      echo "-AnalyzerFactory(name:load$i, StandardTokenizer$3)"
    done
  } >"$1"
}
FILTER=', HunspellStemFilter(dictionary:"bench.dic", affix:"bench.aff")'

# Runs a command in the memory-capped scope of the other benchmarks.
capped() {
  systemd-run --user --scope -q --collect --slice=rucene-tests.slice \
    -p MemorySwapMax=0 -- timeout "$KILL_CAP" "$@"
}

# Benchmark.main reports its own failures and returns 0: look at the output.
run_bench() { # <log> <command...>
  local log="$1"; shift
  (cd "$OUT_DIR" && capped "$@") >"$log" 2>&1 || die "run failed, see $log"
  ! grep -qiE "error|exception" "$log" || die "the algorithm failed, see $log"
}

case "$MODE" in
  time)
    LOADS="${LOADS:-20}"
    write_alg "$OUT_DIR/load.alg" "$LOADS" "$FILTER"
    write_alg "$OUT_DIR/startup.alg" "$LOADS" ""
    TSV="$OUT_DIR/time.tsv"
    : >"$TSV"
    one() { # <build> <alg>
      local bin="$BASE_BIN" t0 t1
      [[ "$1" == base ]] || bin="$HEAD_BIN"
      t0="$(date +%s%N)"
      run_bench "$OUT_DIR/$1-$2.log" "$bin" "$OUT_DIR/$2.alg"
      t1="$(date +%s%N)"
      printf '%s\t%s\t%s\n' "$1" "$2" "$(((t1 - t0) / 1000))" >>"$TSV"
    }
    # Interleaved, the order swapped every round, after one discarded round.
    for ((r = 0; r <= RUNS; r++)); do
      if ((r % 2)); then order=(base head); else order=(head base); fi
      for build in "${order[@]}"; do one "$build" startup; one "$build" load; done
      ((r > 0)) || : >"$TSV"
    done
    quartiles() { # <build> <alg>: Q1, median and Q3 in microseconds
      awk -v b="$1" -v a="$2" '$1 == b && $2 == a {print $3}' "$TSV" | sort -n | awk '
        {v[NR] = $1}
        function q(p,  x, i) {x = 1 + (NR - 1) * p; i = int(x); return v[i] + (x - i) * (v[i < NR ? i + 1 : i] - v[i])}
        END {print q(0.25), q(0.5), q(0.75)}'
    }
    echo "$RUNS runs x $LOADS loads of $DICT ($(sed 1d "$DICT" | wc -l) lines); ms per load, start-up subtracted"
    printf '%-6s %10s %10s %10s\n' build Q1 median Q3
    for build in base head; do
      read -r _ startup _ < <(quartiles "$build" startup)
      quartiles "$build" load | awk -v b="$build" -v s="$startup" -v n="$LOADS" \
        '{printf "%-6s %10.3f %10.3f %10.3f\n", b, ($1 - s) / n / 1000, ($2 - s) / n / 1000, ($3 - s) / n / 1000}'
    done
    ;;
  allocs)
    LOADS="${LOADS:-1}"
    command -v heaptrack >/dev/null || die "heaptrack is not installed"
    write_alg "$OUT_DIR/load.alg" "$LOADS" "$FILTER"
    write_alg "$OUT_DIR/startup.alg" "$LOADS" ""
    calls() { # <build> <binary> <alg>: calls to allocation functions
      local trace="$OUT_DIR/$1-$3.heaptrack"
      rm -f "$trace".*
      run_bench "$trace.log" heaptrack --record-only -o "$trace" "$2" "$OUT_DIR/$3.alg"
      heaptrack_print --flamegraph-cost-type allocations -F "$trace.stacks" \
        -f "$(ls "$trace".*st "$trace".*gz 2>/dev/null | head -1)" >"$trace.txt" 2>/dev/null
      awk '/^calls to allocation functions:/ {print $5}' "$trace.txt"
    }
    LINES_READ="$(sed 1d "$DICT" | grep -cvE '^($|#|	)')"
    echo "$LOADS load(s) of $DICT, $LINES_READ entry lines each"
    declare -A NET
    for build in base head; do
      bin="$BASE_BIN"; [[ "$build" == base ]] || bin="$HEAD_BIN"
      load="$(calls "$build" "$bin" load)"
      startup="$(calls "$build" "$bin" startup)"
      [[ -n "$load" && -n "$startup" ]] || die "no allocation count in $OUT_DIR/$build-*.txt"
      NET[$build]=$((load - startup))
      echo "$build: ${NET[$build]} allocations by the loads"
    done
    awk -v b="${NET[base]}" -v h="${NET[head]}" -v n="$((LOADS * LINES_READ))" \
      'BEGIN {printf "saved: %d allocations, %.3f per entry line\n", b - h, (b - h) / n}'
    # Where they are: about one per entry line in the base, and only the growth
    # of the reused buffer in the head. The frames need line tables.
    for build in base head; do
      awk -v b="$build" '/unescape_entry/ {n += $NF; seen = 1}
        END {printf "%s: %d allocations below unescape_entry%s\n", b, n, seen ? "" : " (no such frame)"}' \
        "$OUT_DIR/$build-load.heaptrack.stacks"
    done
    ;;
  *) die "unknown mode $MODE" ;;
esac
