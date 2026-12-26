//! The priority queue of a sloppy phrase match, ported from
//! `org.apache.lucene.search.PhraseQueue`.

#![deny(unsafe_code)]

use crate::search::phrase_positions::PhrasePositions;

/// A priority queue over the [`PhrasePositions`] of a sloppy phrase match.
///
/// Equivalent to the package-private `final
/// org.apache.lucene.search.PhraseQueue`, which extends
/// `org.apache.lucene.util.PriorityQueue<PhrasePositions>`; it has the
/// operations its only user, the matcher, calls.
///
/// **Divergence from Lucene 10.6.1.** Java's queue holds the
/// `PhrasePositions` objects themselves, and
/// [`SloppyPhraseMatcher`](crate::search::SloppyPhraseMatcher) mutates the very
/// objects it has already handed to the queue. Rust forbids that aliasing, so
/// the queue holds a copy of what `lessThan` reads, which also names the
/// phrase position, and the matcher keeps the objects in one slice.
/// A caller that moves phrase positions while they are queued calls
/// [`refresh`](Self::refresh) before the next queue operation, which then
/// compares what Java compares. `up_heap` and `down_heap` reproduce
/// `org.apache.lucene.util.PriorityQueue` exactly, including the unused slot at
/// index 0.
///
/// PERF (rmp #786): a slot is one integer that orders as `lessThan` does, so a
/// comparison is one instruction on the heap itself; through the ordinals it
/// was two bounds-checked reads of 80-byte objects, and the heap was 22 % of a
/// sloppy phrase search.
#[derive(Debug)]
pub(crate) struct PhraseQueue {
    /// Slots `1..=size` hold the queued phrase positions, each as its
    /// `position` in the high half and its rank in the low half; what the
    /// other slots hold is never read.
    heap: Vec<i64>,
    size: usize,
    /// The rank of each phrase position: its place in the order `lessThan`
    /// gives to phrase positions at one position, by offset, then by `ord`,
    /// which never change.
    ranks: Vec<u32>,
    /// The ordinal of the phrase position of each rank.
    elements: Vec<u32>,
}

impl PhraseQueue {
    /// Creates an empty queue that can hold all of `pps`.
    ///
    /// Equivalent to `PhraseQueue(int)`, whose size is `pps.length`.
    pub(crate) fn new(pps: &[PhrasePositions]) -> Self {
        let mut elements: Vec<u32> = (0..pps.len() as u32).collect();
        elements.sort_by_key(|&i| (pps[i as usize].offset, pps[i as usize].ord));
        let mut ranks = vec![0; pps.len()];
        for (rank, &element) in elements.iter().enumerate() {
            ranks[element as usize] = rank as u32;
        }
        Self {
            heap: vec![0; pps.len().max(1) + 1],
            size: 0,
            ranks,
            elements,
        }
    }

    /// The slot of a phrase position at its current position.
    ///
    /// Slots order as the `final PhraseQueue.lessThan(PhrasePositions,
    /// PhrasePositions)` does: when both are at the same position, the actual
    /// term positions decide, which relies on
    /// `pp.position == tp.position - offset`.
    #[inline(always)]
    fn slot(&self, pps: &[PhrasePositions], element: usize) -> i64 {
        (i64::from(pps[element].position) << 32) | i64::from(self.ranks[element])
    }

    /// The ordinal of the phrase position a slot holds.
    #[inline(always)]
    fn element(&self, slot: i64) -> usize {
        self.elements[slot as u32 as usize] as usize
    }

    /// The position of the least element: Java's `pq.top().position`.
    #[inline(always)]
    pub(crate) fn top_position(&self) -> Option<i32> {
        (self.size > 0).then(|| (self.heap[1] >> 32) as i32)
    }

    /// Removes all the elements from the queue.
    ///
    /// Equivalent to `PriorityQueue.clear()`.
    #[inline]
    pub(crate) fn clear(&mut self) {
        self.size = 0;
    }

    /// Adds an element in `O(log size)` time.
    ///
    /// Equivalent to `PriorityQueue.add(T)`.
    ///
    /// # Panics
    ///
    /// Panics when the queue is already full, which is the
    /// `IndexOutOfBoundsException` Java raises.
    #[inline(always)]
    pub(crate) fn add(&mut self, pps: &[PhrasePositions], element: usize) {
        let index = self.size + 1;
        let node = self.slot(pps, element);
        self.up_heap(index, node);
        self.size = index;
    }

    /// Removes and returns the least element in `O(log size)` time.
    ///
    /// Equivalent to `PriorityQueue.pop()`.
    #[inline(always)]
    pub(crate) fn pop(&mut self) -> Option<usize> {
        if self.size == 0 {
            return None;
        }
        let result = self.heap[1];
        let node = self.heap[self.size];
        self.size -= 1;
        if self.size > 0 {
            self.down_heap(node);
        }
        Some(self.element(result))
    }

    /// Reads the compared values of every queued phrase position again, without
    /// moving any slot.
    ///
    /// Java's queue holds the objects, so each comparison sees their current
    /// position; a caller that moved queued phrase positions calls this before
    /// the next operation on the queue.
    pub(crate) fn refresh(&mut self, pps: &[PhrasePositions]) {
        for i in 1..=self.size {
            self.heap[i] = self.slot(pps, self.element(self.heap[i]));
        }
    }

    /// Equivalent to `PriorityQueue.upHeap(int)`, with the element that
    /// belongs at `orig_pos` in `node`.
    #[inline(always)]
    fn up_heap(&mut self, orig_pos: usize, node: i64) {
        let heap = &mut self.heap[..=orig_pos];
        let mut i = orig_pos;
        let mut j = i >> 1;
        while j > 0 && node < heap[j] {
            heap[i] = heap[j];
            i = j;
            j >>= 1;
        }
        heap[i] = node;
    }

    /// Equivalent to `PriorityQueue.downHeap(1)`, the only position the
    /// methods above start from, with the element that belongs there in `node`.
    #[inline(always)]
    fn down_heap(&mut self, node: i64) {
        let size = self.size;
        let heap = &mut self.heap[..=size];
        let mut i = 1;
        let mut j = i << 1;
        while j <= size {
            // The smaller child.
            let k = j + 1;
            if k <= size && heap[k] < heap[j] {
                j = k;
            }
            if heap[j] >= node {
                break;
            }
            heap[i] = heap[j];
            i = j;
            j = i << 1;
        }
        heap[i] = node;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Java's `PriorityQueue` over the objects themselves: every comparison
    /// reads the current values of the phrase positions.
    struct Reference {
        heap: Vec<usize>,
    }

    impl Reference {
        fn less(pps: &[PhrasePositions], a: usize, b: usize) -> bool {
            let (a, b) = (&pps[a], &pps[b]);
            if a.position == b.position {
                if a.offset == b.offset {
                    a.ord < b.ord
                } else {
                    a.offset < b.offset
                }
            } else {
                a.position < b.position
            }
        }

        fn add(&mut self, pps: &[PhrasePositions], element: usize) {
            self.heap.push(element);
            let mut i = self.heap.len() - 1;
            let mut j = i >> 1;
            while j > 0 && Self::less(pps, element, self.heap[j]) {
                self.heap[i] = self.heap[j];
                i = j;
                j >>= 1;
            }
            self.heap[i] = element;
        }

        fn down(&mut self, pps: &[PhrasePositions]) {
            let size = self.heap.len() - 1;
            let node = self.heap[1];
            let (mut i, mut j, mut k) = (1, 2, 3);
            if k <= size && Self::less(pps, self.heap[k], self.heap[j]) {
                j = k;
            }
            while j <= size && Self::less(pps, self.heap[j], node) {
                self.heap[i] = self.heap[j];
                i = j;
                j = i << 1;
                k = j + 1;
                if k <= size && Self::less(pps, self.heap[k], self.heap[j]) {
                    j = k;
                }
            }
            self.heap[i] = node;
        }

        fn pop(&mut self, pps: &[PhrasePositions]) -> Option<usize> {
            if self.heap.len() == 1 {
                return None;
            }
            let result = self.heap[1];
            let last = self.heap.pop().unwrap();
            if self.heap.len() > 1 {
                self.heap[1] = last;
                self.down(pps);
            }
            Some(result)
        }
    }

    /// The slots hold copies of the positions, so the queue must keep
    /// the layout of Java's heap through every operation, also after queued
    /// phrase positions moved.
    #[test]
    fn the_heap_is_javas_heap_after_every_operation() {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut random = |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % bound
        };
        for round in 0..2000 {
            let n = 1 + random(9) as usize;
            let extreme = round % 10 == 0;
            let mut pps: Vec<PhrasePositions> = (0..n)
                .map(|i| {
                    // Few values, so that positions and offsets tie often;
                    // offsets of both signs.
                    let offset = random(4) as i32 - 2;
                    let mut pp = PhrasePositions::new(i, offset, (n - i) as i32, Vec::new());
                    pp.position = match (extreme, random(3)) {
                        (true, 0) => i32::MIN,
                        (true, 1) => i32::MAX,
                        _ => random(5) as i32 - 2,
                    };
                    pp
                })
                .collect();
            let mut queue = PhraseQueue::new(&pps);
            let mut reference = Reference { heap: vec![0] };
            let mut outside: Vec<usize> = (0..n).collect();
            for _ in 0..40 {
                match random(16) {
                    0..7 if !outside.is_empty() => {
                        let element = outside.swap_remove(random(outside.len() as u64) as usize);
                        queue.add(&pps, element);
                        reference.add(&pps, element);
                    }
                    0..12 => {
                        let popped = queue.pop();
                        assert_eq!(popped, reference.pop(&pps));
                        outside.extend(popped);
                    }
                    12..15 => {
                        for _ in 0..=random(3) {
                            let moved = &mut pps[random(n as u64) as usize].position;
                            *moved = moved.saturating_add(random(2) as i32);
                        }
                        queue.refresh(&pps);
                    }
                    _ => {
                        queue.clear();
                        reference.heap.truncate(1);
                        outside = (0..n).collect();
                    }
                }
                let layout: Vec<usize> = queue.heap[1..=queue.size]
                    .iter()
                    .map(|&slot| queue.element(slot))
                    .collect();
                assert_eq!(layout, reference.heap[1..]);
                assert_eq!(
                    queue.top_position(),
                    reference.heap.get(1).map(|&top| pps[top].position)
                );
            }
        }
    }
}
