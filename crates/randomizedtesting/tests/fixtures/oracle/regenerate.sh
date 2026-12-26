#!/usr/bin/env bash
# Rebuilds the fixtures of crates/randomizedtesting, and those the Lucene
# oracles write for the other crates, from the Java oracles.
#
# Usage: regenerate.sh [LUCENE_VERSION] [ORACLE...]
#
# LUCENE_VERSION is one of the versions tests/jvm_fixture/mod.rs defines, which
# also gives the randomizedtesting version that goes with it and the default
# (DEFAULT_LUCENE). ORACLE... are simple names of main classes of oracles.txt:
# only their lines run and only their fixtures are written; without any, all do.
#
# Requirements: JDK 25 on PATH (`java`; javac is run as the jdk.compiler
# module); in ~/.m2 (or $M2_REPO), of those versions, randomizedtesting-runner,
# lucene-core, lucene-codecs and lucene-test-framework, and junit 4.13.1,
# hamcrest-core 1.3, hamcrest 2.2 and assertj-core 2.2.0; and a checkout of the
# release tag of each project, whose tests SelfTestsOracle, SnippetsOracle and
# FrameworkTestsOracle run:
#   LUCENE_SRC             default /tmp/lucene<version digits>
#   RANDOMIZEDTESTING_SRC  default /tmp/randomizedtesting-<version>
# A missing jar, a missing checkout or a checkout of another version is an error.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
fixtures="$(dirname "$here")"
crate="$(dirname "$(dirname "$fixtures")")"
m2="${M2_REPO:-$HOME/.m2/repository}"

die() {
  echo "regenerate.sh: $*" >&2
  exit 1
}
versions="$(dirname "$(dirname "$crate")")/tests/jvm_fixture/mod.rs"
version="${1:-$(sed -n 's/^pub const DEFAULT_LUCENE: LuceneVersion = LUCENE_\([0-9_]*\);$/\1/p' "$versions" | tr _ .)}"
[ $# -eq 0 ] || shift
runner="$(sed -n "s/^pub const LUCENE_[0-9_]*: LuceneVersion = LuceneVersion::new(\"${version//./\\.}\", \"\([0-9.]*\)\");\$/\1/p" "$versions")"
[ -n "$runner" ] || die "$versions defines no Lucene version '$version'"
for name in "$@"; do
  grep -qE "^([a-z0-9]+\.)*$name( |\$)" "$here/oracles.txt" || die "oracles.txt has no oracle '$name'"
done
only=" $* "

lucene_src="${LUCENE_SRC:-/tmp/lucene${version//./}}"
grep -q "LATEST = LUCENE_${version//./_};" \
  "$lucene_src/lucene/core/src/java/org/apache/lucene/util/Version.java" 2>/dev/null ||
  die "LUCENE_SRC=$lucene_src is no checkout of Lucene tag releases/lucene/$version"
rt_src="${RANDOMIZEDTESTING_SRC:-/tmp/randomizedtesting-$runner}"
grep -q "<version>$runner</version>" "$rt_src/randomized-runner/pom.xml" 2>/dev/null ||
  die "RANDOMIZEDTESTING_SRC=$rt_src is no checkout of randomizedtesting tag release/$runner"

# The jar of $1 (group directory) $2 (artifact) $3 (version).
jar() {
  local path="$m2/$1/$2/$3/$2-$3.jar"
  [ -f "$path" ] || die "the jar of $2 $3 is required: $path"
  echo "$path"
}
cp="$(jar com/carrotsearch/randomizedtesting randomizedtesting-runner "$runner")"
junit="$(jar junit junit 4.13.1)"
# lucene-core, lucene-codecs, lucene-test-framework: the class-path order of the
# port's class loaders (each a child of the previous one, parents scanned
# first), so that SPI scans list the providers in the order the crates do
# (`availableKnnVectorsFormats()` behind `LuceneTestCase.randomVectorFormat`).
core="$(jar org/apache/lucene lucene-core "$version")"
codecs="$(jar org/apache/lucene lucene-codecs "$version")"
framework="$(jar org/apache/lucene lucene-test-framework "$version")"
hamcrest="$(jar org/hamcrest hamcrest 2.2)"
hamcrest_core="$(jar org/hamcrest hamcrest-core 1.3)"
assertj="$(jar org/assertj assertj-core 2.2.0)"
# The Lucene oracles run on Lucene's own Hamcrest (2.2); the others keep junit
# 4.13.1's hamcrest-core 1.3.
lucene_cp="$cp:$junit:$hamcrest:$core:$codecs:$framework"
cp="$cp:$junit:$hamcrest_core"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mapfile -t sources < <(find "$here/src" -name '*.java' | sort)
java -m jdk.compiler/com.sun.tools.javac.Main -nowarn -cp "$lucene_cp" -d "$work/classes" "${sources[@]}"
# The shadow ConcurrentMergeScheduler (Lucene 10.6.1's, with the serial merges of
# BaseFormatSuitesOracle.SERIAL_MERGES_PROPERTY), on BaseFormatSuitesOracle's class path alone.
mapfile -t shadow < <(find "$here/shadow" -name '*.java' | sort)
java -m jdk.compiler/com.sun.tools.javac.Main -nowarn -cp "$lucene_cp" -d "$work/shadow" "${shadow[@]}"
# randomized-runner's own test classes (SelfTestsOracle runs them).
cp="$cp:$assertj"
mapfile -t rt_tests < <(find "$rt_src/randomized-runner/src/test/java" -name '*.java' | sort)
java -m jdk.compiler/com.sun.tools.javac.Main -nowarn -cp "$cp" -d "$work/rt-tests" "${rt_tests[@]}"
cp="$cp:$work/rt-tests"
# Lucene's own lucene/test-framework tests (FrameworkTestsOracle runs them).
mapfile -t lt_tests < <(find "$lucene_src/lucene/test-framework/src/test" -name '*.java' | sort)
java -m jdk.compiler/com.sun.tools.javac.Main -nowarn -cp "$lucene_cp" -d "$work/lucene-tests" "${lt_tests[@]}"
lucene_cp="$lucene_cp:$work/lucene-tests"
mkdir -p "$work/out"
grep -v '^#' "$here/oracles.txt" | while read -r main extra; do
  [ -n "$main" ] || continue
  [ "$only" = "  " ] || [[ "$only" == *" ${main##*.} "* ]] || continue
  extra="${extra//@RANDOMIZEDTESTING_SRC@/$rt_src}"
  main_cp="$cp"
  case "$main" in org.apache.lucene.*) main_cp="$lucene_cp" ;; esac
  if [ "$main" = org.apache.lucene.tests.index.BaseFormatSuitesOracle ]; then
    main_cp="$work/shadow:$main_cp"
  fi
  # --add-opens: ZigguratOracle reads RandomSupport.DoubleZigguratTables,
  # TimeZoneOracle the transition table of sun.util.calendar.ZoneInfo.
  # useScalarFMA: Lucene fuses the scalar vector kernels on some processors
  # only; without it the recorded scores do not depend on the machine.
  # shellcheck disable=SC2086 # `extra` holds the further arguments.
  java -ea -Dlucene.useScalarFMA=false --add-opens java.base/jdk.internal.util.random=ALL-UNNAMED \
    --add-opens java.base/sun.util.calendar=ALL-UNNAMED \
    -cp "$work/classes:$main_cp" "$main" "$work/out" $extra 2>/dev/null
done
shopt -s nullglob
for f in "$work/out"/*.tsv; do
  cp "$f" "$fixtures/"
done
# Data the crate itself embeds (JDK 25 lists), not test fixtures.
for f in available_locales.txt available_time_zones.txt bmp_decimal_zeros.txt ziggurat_tables.rs; do
  [ -f "$work/out/$f" ] && cp "$work/out/$f" "$crate/src/jdk/data/$f"
done
# The fixtures of the other crates of the workspace, written by the Lucene
# oracles under out/<crate>/: *.tsv to <crate>/tests/fixtures/, the JDK data
# lists to <crate>/src/jdk/data/.
for dir in "$work/out"/*/; do
  [ -d "$dir" ] || continue
  other="$(dirname "$crate")/$(basename "$dir")"
  mkdir -p "$other/tests/fixtures"
  for f in "$dir"*.tsv; do
    cp "$f" "$other/tests/fixtures/"
  done
  for f in available_time_zone_ids.txt; do
    [ -f "$dir$f" ] && cp "$dir$f" "$other/src/jdk/data/$f"
  done
  echo "fixtures regenerated in $other/tests/fixtures"
done
echo "fixtures regenerated in $fixtures (Lucene $version, randomizedtesting $runner)"
