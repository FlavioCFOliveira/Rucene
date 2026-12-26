"""Markdown table of a `run.sh suite`: Rucene against Lucene per algorithm.

Usage: python3 -I suite_table.py <lucene version> <suite dir> <reference.tsv>

Times are the process wall-clock seconds that run.sh writes to
"<suite dir>/<algorithm>/{lucene,rucene}.out.wall", the metric of the
reference (algorithm, lucene_s, rucene_s). R/L below 1.0 means Rucene is
faster. The totals cover only the algorithms that have both a new and a
reference pair, so that the two totals compare the same work.

An algorithm counts as measured only when both engines finished: lucene.out
carries the stamp of <lucene version> and rucene.out reached its end
(rucene.out.ok). Exit status 1 when a reference algorithm is not measured.
"""

import math
import os
import sys


def read(path):
    try:
        with open(path, encoding="utf-8", errors="replace") as f:
            return f.read().strip()
    except OSError:
        return None


def measure(version, d):
    """Return (lucene_s, rucene_s, notes), or None when not measured."""
    if read(f"{d}/lucene.out.lucene-version") != version or read(f"{d}/rucene.out.ok") is None:
        return None
    lucene, rucene = read(f"{d}/lucene.out.wall"), read(f"{d}/rucene.out.wall")
    if not lucene or not rucene:
        return None
    notes = []
    compared = read(f"{d}/compare.txt")
    if not compared:
        notes.append("no report")
    elif "REPORT SHAPE DIVERGES" in compared:
        notes.append("report shape differs")
    if read(f"{d}/lucene.out.lineout") != read(f"{d}/rucene.out.lineout"):
        notes.append("line file differs")
    return float(lucene), float(rucene), ", ".join(notes)


def totals(pairs):
    lucene, rucene = sum(p[0] for p in pairs), sum(p[1] for p in pairs)
    geomean = math.exp(sum(math.log(p[1] / p[0]) for p in pairs) / len(pairs))
    return lucene, rucene, rucene / lucene, geomean


def main():
    if len(sys.argv) != 4:
        sys.exit("usage: suite_table.py <lucene version> <suite dir> <reference.tsv>")
    version, suite, reference = sys.argv[1:]
    ref = {}
    with open(reference, encoding="utf-8") as f:
        rows = [line.rstrip("\n").split("\t") for line in f if not line.startswith("#")]
    for alg, lucene, rucene in rows[1:]:
        ref[alg] = (float(lucene), float(rucene))
    extra = sorted(
        e for e in os.listdir(suite)
        if e not in ref and os.path.isdir(f"{suite}/{e}")
    )
    new = {alg: measure(version, f"{suite}/{alg}") for alg in [*ref, *extra]}

    commits = sorted({read(f"{suite}/{a}/rucene.commit") or "unknown" for a, m in new.items() if m})
    print(f"Rucene {', '.join(commits) or '-'} against Lucene {version}\n")
    print(f"| Algorithm | Lucene {version} (s) | Rucene (s) | R/L | R/L against 10.5.0 | Change | Notes |")
    print("|---|---:|---:|---:|---:|---:|---|")
    for alg, m in new.items():
        old = ref[alg][1] / ref[alg][0] if alg in ref else None
        old_cell = f"{old:.2f}" if old is not None else "-"
        if m is None:
            print(f"| `{alg}` | - | - | - | {old_cell} | - | not measured |")
            continue
        lucene, rucene, notes = m
        ratio = rucene / lucene
        change = f"{ratio - old:+.2f}" if old is not None else "-"
        cell = f"**{ratio:.2f}**" if ratio > 1.0 else f"{ratio:.2f}"
        print(f"| `{alg}` | {lucene:.2f} | {rucene:.2f} | {cell} | {old_cell} | {change} | {notes} |")

    both = [a for a in ref if new[a]]
    if both:
        lucene, rucene, ratio, geomean = totals([new[a] for a in both])
        _, _, old_ratio, old_geomean = totals([ref[a] for a in both])
        print(f"| **Total ({len(both)} of {len(ref)})** | {lucene:.2f} | {rucene:.2f} | {ratio:.3f} "
              f"| {old_ratio:.3f} | {ratio - old_ratio:+.3f} | |")
        print(f"| **Geometric mean** | | | {geomean:.3f} | {old_geomean:.3f} | {geomean - old_geomean:+.3f} | |")
    above = [a for a, m in new.items() if m and m[1] > m[0]]
    print(f"\nAbove 1.0 (trace each one): {', '.join(above) or 'none'}")
    if len(both) < len(ref):
        sys.exit(1)


if __name__ == "__main__":
    main()
