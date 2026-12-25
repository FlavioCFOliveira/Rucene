/*
 * Licensed to the Apache Software Foundation (ASF) under one or more
 * contributor license agreements.  See the NOTICE file distributed with
 * this work for additional information regarding copyright ownership.
 * The ASF licenses this file to You under the Apache License, Version 2.0
 * (the "License"); you may not use this file except in compliance with
 * the License.  You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! The collections of `java.util` the replicator tests use whose order they
//! show: `ConcurrentHashMap<Long, V>` and `PriorityQueue`.

/// `ConcurrentHashMap.TREEIFY_THRESHOLD`.
const TREEIFY_THRESHOLD: usize = 8;
/// `ConcurrentHashMap.UNTREEIFY_THRESHOLD`.
const UNTREEIFY_THRESHOLD: usize = 6;
/// `ConcurrentHashMap.MIN_TREEIFY_CAPACITY`.
const MIN_TREEIFY_CAPACITY: usize = 64;
/// `ConcurrentHashMap.DEFAULT_CAPACITY`.
const DEFAULT_CAPACITY: usize = 16;

/// One mapping, with its spread hash.
struct Entry<V> {
    hash: usize,
    key: i64,
    value: V,
}

/// One bin in iteration order: a list, or a `TreeBin`'s `first` list.
struct Bin<V> {
    entries: Vec<Entry<V>>,
    tree: bool,
}

impl<V> Bin<V> {
    fn list(entries: Vec<Entry<V>>) -> Self {
        Bin {
            entries,
            tree: false,
        }
    }
}

/// `new ConcurrentHashMap<Long, V>()`, with the iteration order of JDK 25 for
/// calls that do not overlap: a caller shares it behind a lock, which makes
/// each call atomic, as Java's are.
///
/// `rucene_replicator::jdk::ConcurrentHashMap` is the same class for `String`
/// keys; only the hash of the key differs.
pub struct ConcurrentHashMap<V> {
    table: Vec<Bin<V>>,
    /// The size at which the table grows.
    size_ctl: usize,
    count: usize,
}

impl<V> Default for ConcurrentHashMap<V> {
    fn default() -> Self {
        ConcurrentHashMap {
            table: Vec::new(),
            size_ctl: 0,
            count: 0,
        }
    }
}

/// `ConcurrentHashMap.spread(Long.valueOf(key).hashCode())`.
fn spread(key: i64) -> usize {
    let key = key as u64;
    let h = (key ^ (key >> 32)) as u32;
    ((h ^ (h >> 16)) & 0x7fff_ffff) as usize
}

impl<V> ConcurrentHashMap<V> {
    /// `new ConcurrentHashMap<>()`.
    pub fn new() -> Self {
        Self::default()
    }

    /// `get(key)`.
    pub fn get(&self, key: &i64) -> Option<&V> {
        if self.table.is_empty() {
            return None;
        }
        self.table[spread(*key) & (self.table.len() - 1)]
            .entries
            .iter()
            .find(|entry| entry.key == *key)
            .map(|entry| &entry.value)
    }

    /// `put(key, value)`: the previous value, if any
    /// (`ConcurrentHashMap.putVal`).
    pub fn put(&mut self, key: i64, value: V) -> Option<V> {
        if self.table.is_empty() {
            self.table = (0..DEFAULT_CAPACITY).map(|_| Bin::list(vec![])).collect();
            self.size_ctl = DEFAULT_CAPACITY - (DEFAULT_CAPACITY >> 2);
        }
        let hash = spread(key);
        let index = hash & (self.table.len() - 1);
        let bin = &mut self.table[index];
        let position = bin.entries.iter().position(|entry| entry.key == key);
        let bin_count = match position {
            _ if bin.tree => 2,
            Some(position) => position + 1,
            None => bin.entries.len(),
        };
        let old = match position {
            Some(position) => Some(std::mem::replace(&mut bin.entries[position].value, value)),
            None => {
                // A list takes a new node at its tail, a tree at its head.
                let at = if bin.tree { 0 } else { bin.entries.len() };
                bin.entries.insert(at, Entry { hash, key, value });
                None
            }
        };
        if bin_count >= TREEIFY_THRESHOLD {
            self.treeify_bin(index);
        }
        if old.is_none() {
            // `addCount(1L, binCount)`.
            self.count += 1;
            while self.count >= self.size_ctl {
                self.transfer();
            }
        }
        old
    }

    /// `treeifyBin(tab, index)`.
    fn treeify_bin(&mut self, index: usize) {
        let n = self.table.len();
        if n < MIN_TREEIFY_CAPACITY {
            // `tryPresize(n << 1)`.
            let size = n << 1;
            let target = (size + (size >> 1) + 1).next_power_of_two();
            while target > self.size_ctl {
                self.transfer();
            }
        } else {
            self.table[index].tree = true;
        }
    }

    /// `transfer(tab, null)`: doubles the table.
    fn transfer(&mut self) {
        let n = self.table.len();
        let mut low = Vec::with_capacity(n << 1);
        let mut high = Vec::with_capacity(n);
        for bin in std::mem::take(&mut self.table) {
            let (l, h) = if bin.tree {
                let (l, h): (Vec<_>, Vec<_>) =
                    bin.entries.into_iter().partition(|e| e.hash & n == 0);
                let as_bin = |entries: Vec<Entry<V>>| Bin {
                    tree: entries.len() > UNTREEIFY_THRESHOLD,
                    entries,
                };
                (as_bin(l), as_bin(h))
            } else {
                Self::split_list(bin.entries, n)
            };
            low.push(l);
            high.push(h);
        }
        low.append(&mut high);
        self.table = low;
        self.size_ctl = (n << 1) - (n >> 1);
    }

    /// Splits a list bin: the longest tail that goes to one side keeps its
    /// order, and each entry before it is put at the head of its side.
    fn split_list(mut entries: Vec<Entry<V>>, n: usize) -> (Bin<V>, Bin<V>) {
        let side = |entry: &Entry<V>| entry.hash & n;
        let last_run = (1..entries.len())
            .rev()
            .find(|&p| side(&entries[p]) != side(&entries[p - 1]))
            .unwrap_or(0);
        let tail = entries.split_off(last_run);
        let (mut l, mut h) = match tail.first() {
            Some(first) if side(first) != 0 => (vec![], tail),
            _ => (tail, vec![]),
        };
        for entry in entries {
            if side(&entry) == 0 {
                l.insert(0, entry);
            } else {
                h.insert(0, entry);
            }
        }
        (Bin::list(l), Bin::list(h))
    }

    /// `keySet()` in iteration order.
    pub fn keys(&self) -> impl Iterator<Item = i64> + '_ {
        self.table
            .iter()
            .flat_map(|bin| &bin.entries)
            .map(|entry| entry.key)
    }
}

/// `java.util.PriorityQueue`: a binary heap whose offers, polls and iteration
/// follow the JDK's sifts, so that elements that compare equal leave in the
/// same order. `compare` is the `compareTo` of the elements.
pub struct PriorityQueue<T> {
    queue: Vec<T>,
    compare: fn(&T, &T) -> std::cmp::Ordering,
}

impl<T> PriorityQueue<T> {
    /// `new PriorityQueue<>()`.
    pub fn new(compare: fn(&T, &T) -> std::cmp::Ordering) -> Self {
        PriorityQueue {
            queue: Vec::new(),
            compare,
        }
    }

    /// `isEmpty()`.
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// `offer(e)`.
    pub fn offer(&mut self, e: T) {
        self.queue.push(e);
        // `siftUp(size, e)`.
        let mut k = self.queue.len() - 1;
        while k > 0 {
            let parent = (k - 1) >> 1;
            if (self.compare)(&self.queue[k], &self.queue[parent]).is_ge() {
                break;
            }
            self.queue.swap(k, parent);
            k = parent;
        }
    }

    /// `poll()`: the head, `None` when the queue is empty.
    pub fn poll(&mut self) -> Option<T> {
        if self.queue.is_empty() {
            return None;
        }
        // The last element takes the place of the head, then
        // `siftDown(0, x)`.
        let result = self.queue.swap_remove(0);
        let n = self.queue.len();
        let mut k = 0;
        while k < n >> 1 {
            let mut child = (k << 1) + 1;
            let right = child + 1;
            if right < n && (self.compare)(&self.queue[child], &self.queue[right]).is_gt() {
                child = right;
            }
            if (self.compare)(&self.queue[k], &self.queue[child]).is_le() {
                break;
            }
            self.queue.swap(k, child);
            k = child;
        }
        Some(result)
    }

    /// `iterator()`: the elements in the order of the heap's array.
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.queue.iter()
    }
}
