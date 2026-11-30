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

//! Port of `LRUHashMap.java`, of the Java package
//! `org.apache.lucene.facet.taxonomy`.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hash, Hasher};

/// No neighbour: the end of the access-order list.
const NIL: usize = usize::MAX;

/// Hashes a key as Java's `hashCode()` does for the keys this map holds
/// (`FacetLabel.hashCode()`, written through `write_i32`; `Integer.hashCode`;
/// `Long.hashCode` for `write_i64`), then spreads the bits for the table.
///
/// PERF (rmp #689, F9-1): Java's `HashMap` uses the key's `hashCode()`
/// directly; SipHash over it cost ~1.2 G cycles of the facets taxonomy cache
/// per 739k documents. The hash only places entries in the table: the
/// map's iteration order is its access-order list, never the table's.
#[derive(Debug, Default, Clone, Copy)]
pub struct JavaHashCodeHasher(u64);

impl Hasher for JavaHashCodeHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.wrapping_mul(31).wrapping_add(u64::from(b));
        }
    }

    fn write_i32(&mut self, i: i32) {
        self.0 = self.0.wrapping_mul(31).wrapping_add(u64::from(i as u32));
    }

    fn write_i64(&mut self, i: i64) {
        // `Long.hashCode`: `(int) (value ^ (value >>> 32))`.
        let v = i as u64;
        self.write_i32((v ^ (v >> 32)) as i32);
    }

    fn finish(&self) -> u64 {
        let h = self.0.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        h ^ (h >> 29)
    }
}

type JavaHashBuilder = BuildHasherDefault<JavaHashCodeHasher>;

/// One entry of the access-order list; `entry` is `None` on a free slot.
#[derive(Debug, Clone)]
struct Node<K, V> {
    entry: Option<(K, V)>,
    prev: usize,
    next: usize,
}

/// A simple LRU cache: a map of limited size which, when full, discards the
/// least recently used entry. Access order is that of Java's
/// `LinkedHashMap(16, 0.75f, true)`: `get` and `put` of a present key move it
/// to the most recent end; a `put` that leaves more than `max_size` entries
/// removes the eldest.
///
/// Equivalent to `org.apache.lucene.facet.taxonomy.LRUHashMap`.
///
/// PERF (rmp #689, F9-1): the access order is a doubly linked list over
/// slot indices, as `LinkedHashMap`'s entries are linked: a `get` is one
/// hash lookup and an O(1) relink (`LinkedHashMap.afterNodeAccess`), where
/// the earlier port hashed the key three times and moved a stamp in a
/// `BTreeMap`.
#[derive(Debug, Clone)]
pub struct LRUHashMap<K: Eq + Hash + Clone, V> {
    max_size: usize,
    index: HashMap<K, usize, JavaHashBuilder>,
    nodes: Vec<Node<K, V>>,
    free: Vec<usize>,
    /// The eldest entry (`LinkedHashMap.head`).
    head: usize,
    /// The most recently used entry (`LinkedHashMap.tail`).
    tail: usize,
}

impl<K: Eq + Hash + Clone, V> LRUHashMap<K, V> {
    /// Create a new hash map with a bounded size and with least recently used
    /// entries removed.
    ///
    /// Equivalent to `LRUHashMap(int)`.
    pub fn new(max_size: usize) -> Self {
        Self {
            max_size,
            index: HashMap::with_capacity_and_hasher(16, JavaHashBuilder::default()),
            nodes: Vec::new(),
            free: Vec::new(),
            head: NIL,
            tail: NIL,
        }
    }

    /// Return the max size.
    ///
    /// Equivalent to `getMaxSize()`.
    pub fn get_max_size(&self) -> usize {
        self.max_size
    }

    /// Allows changing the map's maximal number of elements which was defined
    /// at construction time. The change takes effect on the next `put`.
    ///
    /// Equivalent to `setMaxSize(int)`.
    pub fn set_max_size(&mut self, max_size: usize) {
        self.max_size = max_size;
    }

    fn unlink(&mut self, slot: usize) {
        let (prev, next) = (self.nodes[slot].prev, self.nodes[slot].next);
        if prev == NIL {
            self.head = next;
        } else {
            self.nodes[prev].next = next;
        }
        if next == NIL {
            self.tail = prev;
        } else {
            self.nodes[next].prev = prev;
        }
    }

    fn link_last(&mut self, slot: usize) {
        self.nodes[slot].prev = self.tail;
        self.nodes[slot].next = NIL;
        if self.tail == NIL {
            self.head = slot;
        } else {
            self.nodes[self.tail].next = slot;
        }
        self.tail = slot;
    }

    /// `LinkedHashMap.afterNodeAccess`: move the entry to the most recent end.
    fn touch(&mut self, slot: usize) {
        if self.tail != slot {
            self.unlink(slot);
            self.link_last(slot);
        }
    }

    /// `LinkedHashMap.get(Object)` in access order.
    pub fn get(&mut self, key: &K) -> Option<&V> {
        let slot = *self.index.get(key)?;
        self.touch(slot);
        self.nodes[slot].entry.as_ref().map(|(_, v)| v)
    }

    /// `LinkedHashMap.put(K, V)` followed by `removeEldestEntry`.
    pub fn put(&mut self, key: K, value: V) -> Option<V> {
        if let Some(&slot) = self.index.get(&key) {
            let old = self.nodes[slot]
                .entry
                .as_mut()
                .map(|(_, v)| std::mem::replace(v, value));
            self.touch(slot);
            return old;
        }
        let node = Node {
            entry: Some((key.clone(), value)),
            prev: NIL,
            next: NIL,
        };
        let slot = match self.free.pop() {
            Some(slot) => {
                self.nodes[slot] = node;
                slot
            }
            None => {
                self.nodes.push(node);
                self.nodes.len() - 1
            }
        };
        self.index.insert(key, slot);
        self.link_last(slot);
        // `removeEldestEntry(eldest)`: `size() > maxSize`.
        if self.index.len() > self.max_size {
            self.remove_eldest();
        }
        None
    }

    fn remove_slot(&mut self, slot: usize) -> Option<(K, V)> {
        self.unlink(slot);
        self.free.push(slot);
        self.nodes[slot].entry.take()
    }

    fn remove_eldest(&mut self) -> Option<(K, V)> {
        if self.head == NIL {
            return None;
        }
        let slot = self.head;
        let (key, value) = self.remove_slot(slot)?;
        self.index.remove(&key);
        Some((key, value))
    }

    /// `HashMap.remove(Object)`.
    pub fn remove(&mut self, key: &K) -> Option<V> {
        let slot = self.index.remove(key)?;
        self.remove_slot(slot).map(|(_, v)| v)
    }

    /// `HashMap.size()`.
    pub fn size(&self) -> usize {
        self.index.len()
    }

    /// `HashMap.isEmpty()`.
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// `HashMap.clear()`.
    pub fn clear(&mut self) {
        self.index.clear();
        self.nodes.clear();
        self.free.clear();
        self.head = NIL;
        self.tail = NIL;
    }

    /// `HashMap.containsKey(Object)`, which does not count as an access.
    pub fn contains_key(&self, key: &K) -> bool {
        self.index.contains_key(key)
    }

    /// The keys from eldest to most recently used, as `keySet()` iterates.
    pub fn keys(&self) -> impl Iterator<Item = &K> + '_ {
        let mut slot = self.head;
        std::iter::from_fn(move || {
            if slot == NIL {
                return None;
            }
            let node = &self.nodes[slot];
            slot = node.next;
            node.entry.as_ref().map(|(k, _)| k)
        })
    }

    /// Removes up to `n` of the eldest entries, as an iterator over `keySet()`
    /// removing as it goes does.
    pub fn remove_eldest_n(&mut self, n: usize) {
        for _ in 0..n {
            if self.remove_eldest().is_none() {
                break;
            }
        }
    }
}
