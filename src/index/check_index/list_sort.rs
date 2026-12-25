//! `java.util.List.sort(Comparator)` for the segment list of
//! `CheckIndex.checkIndex(List, ExecutorService)`.

use std::cmp::Ordering;

use crate::error::{LuceneError, Result};

/// Lists shorter than this are sorted by one binary insertion sort.
const MIN_MERGE: usize = 32;

/// How many times in a row one run must win before a merge gallops.
const MIN_GALLOP: usize = 7;

/// Sorts `list` as `java.util.List.sort` sorts an `ArrayList`.
///
/// The comparator of `CheckIndex` (`CheckIndex.java:822-834`) prints an error
/// and answers `0` when a segment's size cannot be read, so it is not a
/// consistent order: which pairs are compared, and in which sequence, decides
/// how many error lines are printed and where the segments end up. This is
/// therefore the JDK's own algorithm, the TimSort of `java.util.TimSort`, with
/// the same sequence of comparisons. The crate's
/// [`TimSorter`](crate::util::TimSorter) is Lucene's variant, which compares
/// other pairs.
///
/// # Errors
///
/// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument)
/// when a merge finds the comparator inconsistent, as the JDK throws
/// `IllegalArgumentException("Comparison method violates its general
/// contract!")`; `list` is then partly sorted.
pub(super) fn list_sort<T, C>(list: &mut [T], mut compare: C) -> Result<()>
where
    T: Copy,
    C: FnMut(T, T) -> Ordering,
{
    let len = list.len();
    if len < 2 {
        return Ok(());
    }
    if len < MIN_MERGE {
        let sorted = ascending_run(list, &mut compare);
        binary_insertion_sort(list, sorted, &mut compare);
        return Ok(());
    }

    let min_run = min_run_length(len);
    let mut merger = RunMerger {
        list,
        compare,
        runs: Vec::new(),
        min_gallop: MIN_GALLOP,
    };
    let mut base = 0;
    while base < len {
        let rest = &mut merger.list[base..];
        let mut run = ascending_run(rest, &mut merger.compare);
        if run < min_run {
            let forced = rest.len().min(min_run);
            binary_insertion_sort(&mut rest[..forced], run, &mut merger.compare);
            run = forced;
        }
        merger.runs.push(Run { base, len: run });
        merger.collapse()?;
        base += run;
    }
    merger.force_collapse()
}

/// The length of the run at the start of `list`, reversed in place when it is
/// strictly descending.
fn ascending_run<T: Copy>(list: &mut [T], compare: &mut impl FnMut(T, T) -> Ordering) -> usize {
    if list.len() == 1 {
        return 1;
    }
    let descending = compare(list[1], list[0]).is_lt();
    let mut end = 2;
    while end < list.len() && compare(list[end], list[end - 1]).is_lt() == descending {
        end += 1;
    }
    if descending {
        list[..end].reverse();
    }
    end
}

/// Sorts `list`, whose first `sorted` elements are in order already.
fn binary_insertion_sort<T: Copy>(
    list: &mut [T],
    sorted: usize,
    compare: &mut impl FnMut(T, T) -> Ordering,
) {
    for next in sorted..list.len() {
        let pivot = list[next];
        let (mut low, mut high) = (0, next);
        while low < high {
            let middle = (low + high) / 2;
            if compare(pivot, list[middle]).is_lt() {
                high = middle;
            } else {
                low = middle + 1;
            }
        }
        list[low..=next].rotate_right(1);
    }
}

/// The shortest run worth merging in a list of `len` elements.
fn min_run_length(mut len: usize) -> usize {
    let mut any_bit_dropped = 0;
    while len >= MIN_MERGE {
        any_bit_dropped |= len & 1;
        len >>= 1;
    }
    len + any_bit_dropped
}

/// Counts the leading elements of a run of `len` for which `is_before` holds,
/// probing outwards from `hint` at growing distances and then halving the
/// interval found.
///
/// With `key > element` as the predicate this is the JDK's `gallopLeft`, and
/// with `key >= element` its `gallopRight`.
fn gallop(len: usize, hint: usize, mut is_before: impl FnMut(usize) -> bool) -> usize {
    let (mut last, mut offset) = (0, 1);
    let (mut low, mut high);
    if is_before(hint) {
        let max = len - hint;
        while offset < max && is_before(hint + offset) {
            last = offset;
            offset = 2 * offset + 1;
        }
        low = hint + last + 1;
        high = hint + offset.min(max);
    } else {
        let max = hint + 1;
        while offset < max && !is_before(hint - offset) {
            last = offset;
            offset = 2 * offset + 1;
        }
        low = hint + 1 - offset.min(max);
        high = hint - last;
    }
    while low < high {
        let middle = low + (high - low) / 2;
        if is_before(middle) {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    high
}

/// A sorted run waiting to be merged.
#[derive(Clone, Copy)]
struct Run {
    base: usize,
    len: usize,
}

/// The pending runs of one sort and the state its merges share.
struct RunMerger<'a, T, C> {
    list: &'a mut [T],
    compare: C,
    runs: Vec<Run>,
    /// The winning streak that starts galloping, adapted by every merge.
    min_gallop: usize,
}

impl<T: Copy, C: FnMut(T, T) -> Ordering> RunMerger<'_, T, C> {
    /// Merges until the lengths of the pending runs decrease fast enough
    /// again.
    fn collapse(&mut self) -> Result<()> {
        while self.runs.len() > 1 {
            let mut at = self.runs.len() - 2;
            let len = |run: usize| self.runs[run].len;
            if (at > 0 && len(at - 1) <= len(at) + len(at + 1))
                || (at > 1 && len(at - 2) <= len(at) + len(at - 1))
            {
                if len(at - 1) < len(at + 1) {
                    at -= 1;
                }
            } else if len(at) > len(at + 1) {
                break;
            }
            self.merge_at(at)?;
        }
        Ok(())
    }

    /// Merges every pending run into one.
    fn force_collapse(&mut self) -> Result<()> {
        while self.runs.len() > 1 {
            let mut at = self.runs.len() - 2;
            if at > 0 && self.runs[at - 1].len < self.runs[at + 1].len {
                at -= 1;
            }
            self.merge_at(at)?;
        }
        Ok(())
    }

    /// Merges the pending runs `at` and `at + 1`.
    fn merge_at(&mut self, at: usize) -> Result<()> {
        let right = self.runs.remove(at + 1);
        let left = self.runs[at];
        self.runs[at].len += right.len;

        let Self { list, compare, .. } = self;
        // The elements of the left run that stay where they are.
        let first = list[right.base];
        let skipped = gallop(left.len, 0, |i| compare(first, list[left.base + i]).is_ge());
        let left = Run {
            base: left.base + skipped,
            len: left.len - skipped,
        };
        if left.len == 0 {
            return Ok(());
        }
        // The elements of the right run that stay where they are.
        let last = list[right.base - 1];
        let right_len = gallop(right.len, right.len - 1, |i| {
            compare(last, list[right.base + i]).is_gt()
        });
        if right_len == 0 {
            return Ok(());
        }
        if left.len <= right_len {
            self.merge_low(left.base, left.len, right_len)
        } else {
            self.merge_high(left.base, left.len, right_len)
        }
    }

    /// Merges two adjacent runs from their start, the left one, copied aside,
    /// being the shorter.
    ///
    /// What is left of the runs is always the last `len1` elements of the copy
    /// and the `len2` elements before `end`, and the next element is written
    /// `len1 + len2` before `end`.
    fn merge_low(&mut self, base: usize, mut len1: usize, mut len2: usize) -> Result<()> {
        let Self {
            list,
            compare,
            min_gallop,
            ..
        } = self;
        let copy = list[base..base + len1].to_vec();
        let copied = len1;
        let end = base + len1 + len2;

        // The first element of the right run is known to come first.
        list[base] = list[end - len2];
        len2 -= 1;
        let mut streak = *min_gallop;
        if len2 > 0 && len1 > 1 {
            'merge: loop {
                let (mut count1, mut count2) = (0, 0);
                loop {
                    if compare(list[end - len2], copy[copied - len1]).is_lt() {
                        list[end - len1 - len2] = list[end - len2];
                        len2 -= 1;
                        count2 += 1;
                        count1 = 0;
                        if len2 == 0 {
                            break 'merge;
                        }
                    } else {
                        list[end - len1 - len2] = copy[copied - len1];
                        len1 -= 1;
                        count1 += 1;
                        count2 = 0;
                        if len1 == 1 {
                            break 'merge;
                        }
                    }
                    if (count1 | count2) >= streak {
                        break;
                    }
                }
                loop {
                    let key = list[end - len2];
                    count1 = gallop(len1, 0, |i| compare(key, copy[copied - len1 + i]).is_ge());
                    if count1 != 0 {
                        let to = end - len1 - len2;
                        let from = copied - len1;
                        list[to..to + count1].copy_from_slice(&copy[from..from + count1]);
                        len1 -= count1;
                        if len1 <= 1 {
                            break 'merge;
                        }
                    }
                    list[end - len1 - len2] = list[end - len2];
                    len2 -= 1;
                    if len2 == 0 {
                        break 'merge;
                    }
                    let key = copy[copied - len1];
                    count2 = gallop(len2, 0, |i| compare(key, list[end - len2 + i]).is_gt());
                    if count2 != 0 {
                        let from = end - len2;
                        list.copy_within(from..from + count2, from - len1);
                        len2 -= count2;
                        if len2 == 0 {
                            break 'merge;
                        }
                    }
                    list[end - len1 - len2] = copy[copied - len1];
                    len1 -= 1;
                    if len1 == 1 {
                        break 'merge;
                    }
                    streak = streak.saturating_sub(1);
                    if count1 < MIN_GALLOP && count2 < MIN_GALLOP {
                        break;
                    }
                }
                // Leaving gallop mode is penalised.
                streak += 2;
            }
            *min_gallop = streak.max(1);
        }

        if len1 == 0 {
            return Err(inconsistent_comparator());
        }
        if len2 > 0 {
            // One element of the copy is left, the greatest.
            list.copy_within(end - len2..end, end - len2 - 1);
            list[end - 1] = copy[copied - 1];
        } else {
            list[end - len1..end].copy_from_slice(&copy[copied - len1..]);
        }
        Ok(())
    }

    /// Merges two adjacent runs from their end, the right one, copied aside,
    /// being the shorter.
    ///
    /// What is left of the runs is always the `len1` elements from `base` and
    /// the first `len2` elements of the copy, and the next element is written
    /// `len1 + len2 - 1` after `base`.
    fn merge_high(&mut self, base: usize, mut len1: usize, mut len2: usize) -> Result<()> {
        let Self {
            list,
            compare,
            min_gallop,
            ..
        } = self;
        let list = &mut list[base..];
        let copy = list[len1..len1 + len2].to_vec();

        // The last element of the left run is known to come last.
        len1 -= 1;
        list[len1 + len2] = list[len1];
        let mut streak = *min_gallop;
        if len1 > 0 && len2 > 1 {
            'merge: loop {
                let (mut count1, mut count2) = (0, 0);
                loop {
                    if compare(copy[len2 - 1], list[len1 - 1]).is_lt() {
                        len1 -= 1;
                        list[len1 + len2] = list[len1];
                        count1 += 1;
                        count2 = 0;
                        if len1 == 0 {
                            break 'merge;
                        }
                    } else {
                        len2 -= 1;
                        list[len1 + len2] = copy[len2];
                        count2 += 1;
                        count1 = 0;
                        if len2 == 1 {
                            break 'merge;
                        }
                    }
                    if (count1 | count2) >= streak {
                        break;
                    }
                }
                loop {
                    let key = copy[len2 - 1];
                    let kept = gallop(len1, len1 - 1, |i| compare(key, list[i]).is_ge());
                    count1 = len1 - kept;
                    if count1 != 0 {
                        list.copy_within(kept..len1, kept + len2);
                        len1 = kept;
                        if len1 == 0 {
                            break 'merge;
                        }
                    }
                    len2 -= 1;
                    list[len1 + len2] = copy[len2];
                    if len2 == 1 {
                        break 'merge;
                    }
                    let key = list[len1 - 1];
                    let kept = gallop(len2, len2 - 1, |i| compare(key, copy[i]).is_gt());
                    count2 = len2 - kept;
                    if count2 != 0 {
                        list[len1 + kept..len1 + len2].copy_from_slice(&copy[kept..len2]);
                        len2 = kept;
                        if len2 <= 1 {
                            break 'merge;
                        }
                    }
                    len1 -= 1;
                    list[len1 + len2] = list[len1];
                    if len1 == 0 {
                        break 'merge;
                    }
                    streak = streak.saturating_sub(1);
                    if count1 < MIN_GALLOP && count2 < MIN_GALLOP {
                        break;
                    }
                }
                // Leaving gallop mode is penalised.
                streak += 2;
            }
            *min_gallop = streak.max(1);
        }

        if len2 == 0 {
            return Err(inconsistent_comparator());
        }
        if len1 > 0 {
            // One element of the copy is left, the smallest.
            list.copy_within(..len1, 1);
            list[0] = copy[0];
        } else {
            list[..len2].copy_from_slice(&copy[..len2]);
        }
        Ok(())
    }
}

/// `IllegalArgumentException("Comparison method violates its general
/// contract!")`.
fn inconsistent_comparator() -> LuceneError {
    LuceneError::illegal_argument("Comparison method violates its general contract!".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::census_gap_tests::run_index_oracle;

    /// The comparator `RuceneFixIndexOracle.compare` defines, with the digest
    /// of the pairs it is asked about.
    struct Probe<'a> {
        mode: i32,
        values: &'a [i64],
        comparisons: i32,
        digest: i64,
    }

    impl Probe<'_> {
        fn compare(&mut self, a: i32, b: i32) -> Ordering {
            self.comparisons += 1;
            self.digest = self
                .digest
                .wrapping_mul(1_000_003)
                .wrapping_add(i64::from(a))
                .wrapping_mul(1_000_003)
                .wrapping_add(i64::from(b));
            if self.mode < 0 {
                return ((a * 7 + b * 13) % 5 - 2).cmp(&0);
            }
            if self.mode > 0 && (a * 31 + b * 17) % self.mode == 0 {
                return Ordering::Equal;
            }
            self.values[a as usize].cmp(&self.values[b as usize])
        }
    }

    /// Lists of random, sorted, reversed, nearly equal and run-shaped values.
    fn values(shape: usize, len: usize) -> Vec<i64> {
        let mut state = 0x9E37_79B9_7F4A_7C15u64 ^ ((shape as u64) << 32) ^ len as u64;
        let mut next = |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % bound) as i64
        };
        (0..len as i64)
            .map(|i| match shape {
                0 => next(1_000_000),
                1 => i,
                2 => -i,
                3 => next(4),
                // Runs of 100 that interleave, so that merges gallop.
                _ => i % 100 * 10 + i / 100 % 7 + next(2),
            })
            .collect()
    }

    /// `java.util.List.sort` of the JDK that runs the oracle asks its
    /// comparator about the same pairs in the same sequence, leaves the same
    /// order and reports an inconsistent comparator in the same cases: for
    /// every size up to 200 and four above 1,000, with a consistent
    /// comparator, with two that answer `0` for some pairs, as `CheckIndex`'s
    /// does for a segment whose size it cannot read, and with one that is no
    /// order at all.
    #[test]
    fn sorts_with_the_comparisons_of_java_util_list_sort() {
        let sizes = (0..=200).chain([1024, 1500, 2777, 5000]);
        let mut cases = Vec::new();
        for (n, len) in sizes.enumerate() {
            for mode in [0i32, 3, 11, -1] {
                for shape in 0..5 {
                    // Every shape for the long lists, one in turn for the others.
                    if len > 200 || (n + mode.unsigned_abs() as usize) % 5 == shape {
                        cases.push((mode, values(shape, len)));
                    }
                }
            }
        }
        let input: String = cases
            .iter()
            .map(|(mode, values)| {
                let texts: Vec<String> = values.iter().map(i64::to_string).collect();
                format!("{mode} {}\n", texts.join(","))
            })
            .collect();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sort.txt");
        std::fs::write(&file, input).unwrap();
        let expected = run_index_oracle(&["sort", file.to_str().unwrap()]);
        assert_eq!(expected.len(), cases.len());

        let mut contract_errors = 0;
        for ((mode, values), expected) in cases.iter().zip(&expected) {
            let mut list: Vec<i32> = (0..values.len() as i32).collect();
            let mut probe = Probe {
                mode: *mode,
                values,
                comparisons: 0,
                digest: 0,
            };
            let outcome = match list_sort(&mut list, |a, b| probe.compare(a, b)) {
                Ok(()) => format!("{list:?}").replace(' ', ""),
                Err(error) => {
                    contract_errors += 1;
                    let text = error.to_string();
                    assert_eq!(
                        text,
                        "illegal argument: Comparison method violates its \
                         general contract!"
                    );
                    text.split_once(": ").unwrap().1.to_string()
                }
            };
            assert_eq!(
                &format!("{} {} {outcome}", probe.comparisons, probe.digest),
                expected,
                "mode {mode}, {} values",
                values.len()
            );
        }
        assert!(contract_errors > 0, "no input raised the contract error");
    }
}
