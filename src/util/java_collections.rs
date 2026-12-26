//! Iteration-order-faithful ports of the `java.util` collections whose order
//! Lucene 10.6.1 writes into an index file.
//!
//! | Rucene | Apache Lucene Core 10.6.1 |
//! | --- | --- |
//! | [`JavaHashMap`] | the `java.util.HashMap` behind `FieldInfo.attributes`, `SegmentInfo.attributes`, `SegmentInfos.userData` and `ReadersAndUpdates.pendingDVUpdates` |
//! | [`JavaHashSet`] | the `java.util.HashSet` behind `SegmentInfo.setFiles` |
//! | [`ImmutableSet`] | the unmodifiable set `Set.of`/`Set.copyOf` return, behind `IndexWriter.getFieldNames()` |
//!
//! # Why the order is part of the file
//!
//! `DataOutput.writeMapOfStrings` and `DataOutput.writeSetOfStrings` write a
//! count and then walk the collection in *iteration order*
//! (`DataOutput.java:304-310` and `:321-326`). Nothing in the format fixes that
//! order, so the bytes a writer produces are whatever its map happened to
//! iterate. Reproducing Lucene's files byte for byte therefore means
//! reproducing the iteration order of the exact `java.util` implementation
//! Lucene holds at each of those call sites — see the module-level notes on
//! [`crate::index::segment_info::SegmentInfo`] for the sites where that
//! implementation is *not* a `HashMap` and the order is consequently not
//! reproducible at all.
//!
//! [`std::collections::HashMap`] cannot stand in: its iteration order comes
//! from a per-process random seed, so it is not even stable between two runs of
//! Rucene itself.
//!
//! # What is reproduced
//!
//! Everything that decides `java.util.HashMap`'s iteration order:
//!
//! * the spreading function `h ^ (h >>> 16)` over `String.hashCode()`
//!   (`HashMap.hash`), ported as [`spread`];
//! * a table whose length is always a power of two, with the bucket index
//!   `hash & (n - 1)`;
//! * insertion-ordered chains within a bucket, appended at the tail;
//! * the capacity policy — a lazily allocated table of 16 for
//!   `new HashMap<>()`, `tableSizeFor` for `new HashMap<>(int)`, and the
//!   pre-sizing `new HashMap<>(Map)` performs — because the table length is
//!   what the bucket index is taken modulo, so two maps holding the same
//!   entries iterate differently when their capacity histories differ;
//! * the doubling resize, including its threshold arithmetic and its
//!   order-preserving split of each bucket;
//! * the extra resize `treeifyBin` performs when a bucket grows past
//!   `TREEIFY_THRESHOLD` while the table is still shorter than
//!   `MIN_TREEIFY_CAPACITY`.
//!
//! Every one of those is checked against a running JVM by
//! `tests/portability/java_collections.rs`, which drives
//! `JavaCollectionsFixture` over randomised key sets and compares the orders
//! entry by entry.
//!
//! # What is not reproduced
//!
//! When a bucket reaches `TREEIFY_THRESHOLD + 1` entries *and* the table is at
//! least `MIN_TREEIFY_CAPACITY` long, `java.util.HashMap` converts that bucket
//! into a red-black tree and `moveRootToFront` re-heads the bucket's chain at
//! the tree root, so the chain is no longer in insertion order. This port keeps
//! the chain.
//!
//! Reaching that state needs keys whose `String.hashCode` collides: every key
//! past the eighth in one bucket makes `treeifyBin` double the table, so the
//! table reaches 64 long before any load factor would take it there. Measured
//! against a JVM by
//! `java_collections::colliding_buckets_agree_with_the_jvm_up_to_the_treeify_boundary`,
//! the orders agree for up to **ten** keys sharing a bucket and diverge at the
//! eleventh — not at the 49 entries a load-factor resize to 64 would need. The
//! keys Lucene's own code puts in these maps are fixed strings that do not
//! collide, so no `.fnm`, `.si` or `segments_N` Lucene writes can reach it;
//! eleven colliding keys in a caller-supplied
//! `IndexWriter.setLiveCommitData` can. The condition is observable through
//! [`JavaHashMap::is_treeified`], and the divergence past it is measured by
//! `java_collections::treeified_bucket_is_the_one_shape_the_port_does_not_order_like_java`
//! rather than assumed away.

#![deny(unsafe_code)]

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;

/// `HashMap.DEFAULT_INITIAL_CAPACITY`, the table length a lazily allocated
/// table gets.
pub const DEFAULT_INITIAL_CAPACITY: usize = 1 << 4;

/// `HashMap.MAXIMUM_CAPACITY`.
pub const MAXIMUM_CAPACITY: usize = 1 << 30;

/// `HashMap.DEFAULT_LOAD_FACTOR`.
pub const DEFAULT_LOAD_FACTOR: f32 = 0.75;

/// `HashMap.TREEIFY_THRESHOLD`.
pub const TREEIFY_THRESHOLD: usize = 8;

/// `HashMap.MIN_TREEIFY_CAPACITY`.
pub const MIN_TREEIFY_CAPACITY: usize = 64;

/// `java.lang.String.hashCode()`.
///
/// The sum `s[0]*31^(n-1) + s[1]*31^(n-2) + ... + s[n-1]` over the string's
/// UTF-16 code units, in wrapping 32-bit arithmetic. Iterating Rust `char`s
/// instead would disagree on every string outside the basic multilingual plane,
/// where one `char` is two code units.
pub fn java_string_hash_code(s: &str) -> i32 {
    let mut h: i32 = 0;
    // PERF: an ASCII string's UTF-16 units are its bytes, so they are read
    // directly, without decoding the UTF-8.
    if s.is_ascii() {
        for &byte in s.as_bytes() {
            h = h.wrapping_mul(31).wrapping_add(i32::from(byte));
        }
        return h;
    }
    for unit in s.encode_utf16() {
        h = h.wrapping_mul(31).wrapping_add(i32::from(unit));
    }
    h
}

/// `HashMap.hash(Object)`: `(h = key.hashCode()) ^ (h >>> 16)`.
///
/// The XOR folds the high bits down, so they still influence the bucket index
/// after the mask `hash & (n - 1)` has thrown them away.
pub fn spread(key: &str) -> i32 {
    let h = java_string_hash_code(key);
    h ^ ((h as u32) >> 16) as i32
}

/// `HashMap.tableSizeFor(int)`: the smallest power of two `>= cap`.
///
/// Java computes it as `-1 >>> Integer.numberOfLeadingZeros(cap - 1)`, whose
/// shift distance is masked to five bits, so `cap` of 0 or 1 both leave the
/// intermediate at `-1` and return 1.
pub fn table_size_for(cap: i32) -> i32 {
    let leading = (cap.wrapping_sub(1) as u32).leading_zeros() & 31;
    let n = (u32::MAX >> leading) as i32;
    if n < 0 {
        1
    } else if n as usize >= MAXIMUM_CAPACITY {
        MAXIMUM_CAPACITY as i32
    } else {
        n + 1
    }
}

/// The bucket index `(n - 1) & hash`.
fn index_for(hash: i32, n: usize) -> usize {
    (hash as u32 as usize) & (n - 1)
}

/// The `String` a key holds, whichever way it holds it.
fn key_str<K: Borrow<str>>(key: &K) -> &str {
    key.borrow()
}

/// Moves one bucket of an old table into `new_table`, appending each entry
/// to the bucket `index` names, in the bucket's order.
///
/// PERF: Java's `resize` relinks the existing nodes of a bucket into its low
/// and high lists and allocates nothing but the new table. A bucket whose entries all land in one bucket
/// that is still empty — every bucket of one entry, and most others — moves
/// whole here, its storage included, instead of being copied entry by entry
/// into a freshly allocated chain. The resulting chains are the same either
/// way: the moved bucket keeps its order, and the target was empty.
fn rehash_bucket<E>(new_table: &mut [Vec<E>], bucket: Vec<E>, index: impl Fn(&E) -> usize) {
    let Some(first) = bucket.first() else {
        return;
    };
    let target = index(first);
    if new_table[target].is_empty() && bucket.iter().all(|entry| index(entry) == target) {
        new_table[target] = bucket;
        return;
    }
    for entry in bucket {
        let i = index(&entry);
        new_table[i].push(entry);
    }
}

/// The end of a bucket's chain, Java's `null` `next` link.
const NIL: u32 = u32::MAX;

/// One `HashMap.Node`: its cached hash, key, value and `next` link, an index
/// into the map's node storage.
#[derive(Clone, Debug)]
struct Node<K, V> {
    hash: i32,
    next: u32,
    key: K,
    value: V,
}

/// A `java.util.HashMap<String, V>` with Java's iteration order.
///
/// Equivalent to `java.util.HashMap` for the operations Lucene performs on the
/// maps whose order reaches an index file: the `Map<String, String>` maps it
/// serialises, and `ReadersAndUpdates.pendingDVUpdates`, whose field order is
/// the order the doc-values update generations are written in. The type is
/// deliberately `String`-keyed: every such map is keyed by `String`, and a
/// generic key would need a port of `Object.hashCode` per key type that nothing
/// would call.
///
/// `K` only chooses how the `String` key is held: an owned [`String`] (the
/// default), or a type that shares it by reference, as Java's collections
/// share one `String` object, such as
/// [`IndexFileName`](crate::index::IndexFileName). Hash, equality and order are
/// always those of the key's characters ([`spread`] over `K::borrow()`), so the
/// holder never changes the iteration order.
///
/// The load factor is fixed at [`DEFAULT_LOAD_FACTOR`]; Lucene never constructs
/// one of these maps with any other.
///
/// Storage follows `java.util.HashMap`: a table of bucket heads, each the
/// start of a singly linked chain of nodes (`HashMap.Node.next`). The nodes
/// live in one vector and link by index, so a map makes no allocation per
/// bucket.
#[derive(Clone)]
pub struct JavaHashMap<V, K = String> {
    /// `HashMap.table`: the head node of each bucket, [`NIL`] for an empty
    /// one. Empty stands for Java's `null` table, which is what a freshly
    /// constructed map has until its first insertion.
    table: Vec<u32>,
    /// The nodes, in no particular order; the chains order them.
    nodes: Vec<Node<K, V>>,
    /// `HashMap.threshold`. Before the table exists this holds the *initial
    /// capacity* rather than a resize point, exactly as Java overloads it.
    threshold: i32,
    /// Set once a bucket has reached the shape Java would have converted into a
    /// red-black tree; see the module docs.
    treeified: bool,
}

/// `new HashMap<>()`, for any way of holding the key.
impl<V, K> Default for JavaHashMap<V, K> {
    fn default() -> Self {
        JavaHashMap {
            table: Vec::new(),
            nodes: Vec::new(),
            threshold: 0,
            treeified: false,
        }
    }
}

impl<V> JavaHashMap<V> {
    /// `new HashMap<>()`: no table, no threshold. The table is allocated with
    /// [`DEFAULT_INITIAL_CAPACITY`] entries on the first insertion.
    pub fn new() -> Self {
        Self::default()
    }

    /// `new HashMap<>(int initialCapacity)`, which sets
    /// `threshold = tableSizeFor(initialCapacity)` and allocates a table of
    /// exactly that length on the first insertion.
    pub fn with_initial_capacity(initial_capacity: i32) -> Self {
        Self::sized(initial_capacity)
    }
}

/// The nodes of a [`JavaHashMap`] in iteration order: buckets by ascending
/// index, each chain from head to tail.
struct ChainIter<'a, K, V> {
    table: &'a [u32],
    nodes: &'a [Node<K, V>],
    bucket: usize,
    node: u32,
}

impl<'a, K, V> Iterator for ChainIter<'a, K, V> {
    type Item = &'a Node<K, V>;

    #[inline]
    fn next(&mut self) -> Option<&'a Node<K, V>> {
        while self.node == NIL {
            let head = *self.table.get(self.bucket)?;
            self.bucket += 1;
            self.node = head;
        }
        let node = &self.nodes[self.node as usize];
        self.node = node.next;
        Some(node)
    }
}

impl<V, K> JavaHashMap<V, K> {
    /// [`with_initial_capacity`](JavaHashMap::with_initial_capacity), for any
    /// way of holding the key.
    fn sized(initial_capacity: i32) -> Self {
        // `HashMap(int, float)`: `IllegalArgumentException("Illegal initial
        // capacity: " + initialCapacity)`.
        if initial_capacity < 0 {
            crate::store::java_nio_file::throw_unchecked(
                "java.lang.IllegalArgumentException",
                Some(&format!("Illegal initial capacity: {initial_capacity}")),
            );
        }
        JavaHashMap {
            table: Vec::new(),
            nodes: Vec::new(),
            threshold: table_size_for(initial_capacity),
            treeified: false,
        }
    }

    /// `HashMap.size()`.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// `HashMap.isEmpty()`.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// The current table length, or 0 while the table is still unallocated.
    ///
    /// Exposed because it is the modulus the bucket index is taken against, and
    /// so the one piece of internal state the JVM differential test has to be
    /// able to compare.
    pub fn table_length(&self) -> usize {
        self.table.len()
    }

    /// Whether any bucket has reached the shape `java.util.HashMap` would have
    /// turned into a red-black tree, past which this port's iteration order is
    /// no longer Java's. See the module docs.
    pub fn is_treeified(&self) -> bool {
        self.treeified
    }

    /// The nodes in iteration order.
    fn chain_iter(&self) -> ChainIter<'_, K, V> {
        ChainIter {
            table: &self.table,
            nodes: &self.nodes,
            bucket: 0,
            node: NIL,
        }
    }

    /// Puts the nodes in iteration order in their storage, relinking the
    /// chains, so that the storage can be walked (or consumed) in that order.
    fn order_storage_by_iteration(&mut self) {
        let mut order: Vec<u32> = Vec::with_capacity(self.nodes.len());
        for &head in &self.table {
            let mut node = head;
            while node != NIL {
                order.push(node);
                node = self.nodes[node as usize].next;
            }
        }
        if order.iter().enumerate().all(|(i, &node)| i as u32 == node) {
            return;
        }
        // `rank[old]` is the node's place in iteration order.
        let mut rank = vec![0u32; self.nodes.len()];
        for (i, &node) in order.iter().enumerate() {
            rank[node as usize] = i as u32;
        }
        for head in &mut self.table {
            if *head != NIL {
                *head = rank[*head as usize];
            }
        }
        for node in &mut self.nodes {
            if node.next != NIL {
                node.next = rank[node.next as usize];
            }
        }
        // Apply the permutation in place, cycle by cycle.
        for start in 0..rank.len() {
            while rank[start] as usize != start {
                let target = rank[start] as usize;
                self.nodes.swap(start, target);
                rank.swap(start, target);
            }
        }
    }

    /// `HashMap.resize()`.
    ///
    /// The new capacity is the old one doubled, or the threshold when the table
    /// was still unallocated and a capacity had been requested, or
    /// [`DEFAULT_INITIAL_CAPACITY`] otherwise.
    ///
    /// Rehashing preserves each bucket's chain order. Java splits a bucket into
    /// a low and a high list and keeps the relative order of both; since every
    /// node of old bucket `j` lands in new bucket `j` or `j + oldCap`, and no
    /// two old buckets can feed one new bucket, walking the old table in order
    /// and appending each node to its new bucket's tail reproduces exactly
    /// those chains.
    fn resize(&mut self) {
        let old_cap = self.table.len();
        let old_thr = self.threshold;
        let new_cap: usize;
        let mut new_thr: i32 = 0;

        if old_cap > 0 {
            if old_cap >= MAXIMUM_CAPACITY {
                self.threshold = i32::MAX;
                return;
            }
            new_cap = old_cap << 1;
            if new_cap < MAXIMUM_CAPACITY && old_cap >= DEFAULT_INITIAL_CAPACITY {
                new_thr = old_thr << 1;
            }
        } else if old_thr > 0 {
            new_cap = old_thr as usize;
        } else {
            new_cap = DEFAULT_INITIAL_CAPACITY;
            new_thr = (DEFAULT_LOAD_FACTOR * DEFAULT_INITIAL_CAPACITY as f32) as i32;
        }

        if new_thr == 0 {
            let ft = new_cap as f32 * DEFAULT_LOAD_FACTOR;
            new_thr = if new_cap < MAXIMUM_CAPACITY && ft < MAXIMUM_CAPACITY as f32 {
                ft as i32
            } else {
                i32::MAX
            };
        }
        self.threshold = new_thr;

        let old_table = std::mem::replace(&mut self.table, vec![NIL; new_cap]);
        let mut tails = vec![NIL; new_cap];
        for head in old_table {
            let mut node = head;
            while node != NIL {
                let next = self.nodes[node as usize].next;
                self.nodes[node as usize].next = NIL;
                let bucket = index_for(self.nodes[node as usize].hash, new_cap);
                match tails[bucket] {
                    NIL => self.table[bucket] = node,
                    tail => self.nodes[tail as usize].next = node,
                }
                tails[bucket] = node;
                node = next;
            }
        }
    }

    /// Removes the node at `index` from the storage once it is unlinked,
    /// moving the last node into its place and relinking the link that
    /// pointed at the moved node.
    fn swap_remove_node(&mut self, index: usize) -> Node<K, V> {
        let last = self.nodes.len() - 1;
        if index != last {
            let bucket = index_for(self.nodes[last].hash, self.table.len());
            if self.table[bucket] == last as u32 {
                self.table[bucket] = index as u32;
            } else {
                let mut node = self.table[bucket];
                while self.nodes[node as usize].next != last as u32 {
                    node = self.nodes[node as usize].next;
                }
                self.nodes[node as usize].next = index as u32;
            }
        }
        self.nodes.swap_remove(index)
    }
}

impl<V, K: Borrow<str>> JavaHashMap<V, K> {
    /// The node holding `key` (whose `hash(key)` is `hash`), with the node
    /// before it in its chain, or `None`.
    #[inline]
    fn find(&self, hash: i32, key: &str) -> Option<(u32, u32)> {
        if self.table.is_empty() {
            return None;
        }
        let mut prev = NIL;
        let mut node = self.table[index_for(hash, self.table.len())];
        while node != NIL {
            let n = &self.nodes[node as usize];
            if n.hash == hash && key_str(&n.key) == key {
                return Some((prev, node));
            }
            prev = node;
            node = n.next;
        }
        None
    }

    /// `HashMap.get(Object)`.
    pub fn get(&self, key: &str) -> Option<&V> {
        self.find(spread(key), key)
            .map(|(_, node)| &self.nodes[node as usize].value)
    }

    /// Where `key`'s node sits, for [`value_at`](Self::value_at):
    /// `HashMap.get(Object)` split in two, so that the holder of a shared map
    /// that is never mutated can keep the answer without keeping a borrow of
    /// the map.
    pub(crate) fn slot_of(&self, key: &str) -> Option<(usize, usize)> {
        self.find(spread(key), key)
            .map(|(_, node)| (node as usize, 0))
    }

    /// The value at a slot [`slot_of`](Self::slot_of) answered on this same,
    /// unmodified map.
    pub(crate) fn value_at(&self, (node, _): (usize, usize)) -> &V {
        &self.nodes[node].value
    }

    /// `HashMap.containsKey(Object)`.
    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// `HashMap.put(K, V)`, returning the previous value as Java does.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        let hash = spread(key_str(&key));
        self.insert_with_hash(hash, key, value)
    }

    /// [`insert`](Self::insert) for a key whose `hash(key)` is already known:
    /// the hash this or another map stored for the same characters. Java's
    /// `String` caches its `hashCode()`, so `put` of a key already in a map
    /// recomputes nothing; this is that path.
    pub(crate) fn insert_with_hash(&mut self, hash: i32, key: K, value: V) -> Option<V> {
        debug_assert_eq!(hash, spread(key_str(&key)));
        if self.table.is_empty() {
            self.resize();
        }
        let n = self.table.len();
        let bucket = index_for(hash, n);
        // `putVal` walks the chain, counting its links, and appends at the
        // tail.
        let mut tail = NIL;
        let mut node = self.table[bucket];
        let mut bin_count = 0;
        while node != NIL {
            let existing = &mut self.nodes[node as usize];
            if existing.hash == hash && key_str(&existing.key) == key_str(&key) {
                return Some(std::mem::replace(&mut existing.value, value));
            }
            tail = node;
            node = existing.next;
            bin_count += 1;
        }
        let new = self.nodes.len() as u32;
        self.nodes.push(Node {
            hash,
            next: NIL,
            key,
            value,
        });
        match tail {
            NIL => self.table[bucket] = new,
            tail => self.nodes[tail as usize].next = new,
        }
        // `putVal` counts the links it walked before appending, so a bucket that
        // already held `TREEIFY_THRESHOLD` nodes triggers `treeifyBin` — which
        // resizes instead of building a tree while the table is short.
        if bin_count + 1 > TREEIFY_THRESHOLD {
            if n < MIN_TREEIFY_CAPACITY {
                self.resize();
            } else {
                self.treeified = true;
            }
        }
        if self.nodes.len() as i32 > self.threshold {
            self.resize();
        }
        None
    }

    /// `HashMap.get(Object)`, returning the value for in-place change.
    pub fn get_mut(&mut self, key: &str) -> Option<&mut V> {
        let (_, node) = self.find(spread(key), key)?;
        Some(&mut self.nodes[node as usize].value)
    }

    /// `HashMap.computeIfAbsent(K, Function)` with a mapping function that
    /// never returns `null`: returns the value mapped to `key`, inserting
    /// `make()` first when there is none.
    ///
    /// Its insertion is not `put`'s, and the difference is visible in the
    /// iteration order, so it is ported separately from JDK 21's
    /// `HashMap.computeIfAbsent`:
    ///
    /// * the table is resized *before* the lookup when `size > threshold` (or
    ///   when it is still unallocated), never after the insertion — so the
    ///   entry that crosses the threshold does not trigger the resize itself;
    /// * the new node becomes the head of its bucket
    ///   (`tab[i] = newNode(hash, key, v, first)`), not its tail;
    /// * `treeifyBin` runs when the bucket already held
    ///   `TREEIFY_THRESHOLD - 1` nodes, one node earlier than in `putVal`.
    pub fn compute_if_absent(&mut self, key: &str, make: impl FnOnce() -> V) -> &mut V
    where
        K: for<'a> From<&'a str>,
    {
        if self.nodes.len() as i32 > self.threshold || self.table.is_empty() {
            self.resize();
        }
        let hash = spread(key);
        let n = self.table.len();
        let bucket = index_for(hash, n);
        let mut node = self.table[bucket];
        let mut bin_count = 0;
        while node != NIL {
            let existing = &self.nodes[node as usize];
            if existing.hash == hash && key_str(&existing.key) == key {
                return &mut self.nodes[node as usize].value;
            }
            node = existing.next;
            bin_count += 1;
        }
        let new = self.nodes.len() as u32;
        self.nodes.push(Node {
            hash,
            next: self.table[bucket],
            key: K::from(key),
            value: make(),
        });
        self.table[bucket] = new;
        if bin_count >= TREEIFY_THRESHOLD - 1 {
            if n < MIN_TREEIFY_CAPACITY {
                self.resize();
            } else {
                self.treeified = true;
            }
        }
        // A resize relinks the nodes but never moves them.
        &mut self.nodes[new as usize].value
    }

    /// `HashMap.remove(Object)`.
    pub fn remove(&mut self, key: &str) -> Option<V> {
        let (prev, node) = self.find(spread(key), key)?;
        let next = self.nodes[node as usize].next;
        match prev {
            NIL => {
                let bucket = index_for(self.nodes[node as usize].hash, self.table.len());
                self.table[bucket] = next;
            }
            prev => self.nodes[prev as usize].next = next,
        }
        Some(self.swap_remove_node(node as usize).value)
    }

    /// `HashMap.clear()`, which keeps the table it has and empties its buckets.
    pub fn clear(&mut self) {
        self.table.fill(NIL);
        self.nodes.clear();
        self.treeified = false;
    }

    /// Iterates the entries in `HashMap.entrySet()` order: buckets by ascending
    /// index, and within a bucket the chain from head to tail.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.chain_iter().map(|n| (&n.key, &n.value))
    }

    /// Iterates the keys in `HashMap.keySet()` order.
    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.iter().map(|(k, _)| k)
    }

    /// Iterates the values in `HashMap.values()` order.
    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, v)| v)
    }

    /// Iterates the entries in `HashMap.entrySet()` order, with each value
    /// open to in-place change (`Map.Entry.setValue`).
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&K, &mut V)> {
        self.order_storage_by_iteration();
        self.nodes.iter_mut().map(|n| (&n.key, &mut n.value))
    }

    /// `HashMap.putMapEntries(Map, boolean)`, the body shared by the copy
    /// constructor and `putAll`.
    ///
    /// `size` is the source map's size, which Java reads once up front and uses
    /// to pre-size the table before inserting anything. Doing that changes the
    /// resulting capacity, and therefore the iteration order, relative to the
    /// same entries inserted one by one.
    fn put_map_entries<I>(&mut self, entries: I, size: usize)
    where
        I: IntoIterator<Item = (K, V)>,
    {
        if size == 0 {
            return;
        }
        if self.table.is_empty() {
            // `Math.ceil(s / (double) loadFactor)`. JDK 18 and earlier computed
            // `(int)((float) s / loadFactor + 1.0f)`, which sizes a 12-entry
            // copy to 32 instead of 16 and so iterates in a different order;
            // the JVM differential test discriminates between the two at sizes
            // 3, 12 and 24.
            let dt = (size as f64 / DEFAULT_LOAD_FACTOR as f64).ceil();
            let t = if dt < MAXIMUM_CAPACITY as f64 {
                dt as i32
            } else {
                MAXIMUM_CAPACITY as i32
            };
            if t > self.threshold {
                self.threshold = table_size_for(t);
            }
        } else {
            while size as i32 > self.threshold && self.table.len() < MAXIMUM_CAPACITY {
                self.resize();
            }
        }
        for (key, value) in entries {
            self.insert(key, value);
        }
    }

    /// `HashMap.putAll(Map)`.
    pub fn put_all<I>(&mut self, entries: I)
    where
        I: IntoIterator<Item = (K, V)>,
        I::IntoIter: ExactSizeIterator,
    {
        let iter = entries.into_iter();
        let size = iter.len();
        self.put_map_entries(iter, size);
    }

    /// A copy of this map whose keys are `key` applied to each of its keys:
    /// the same table length, threshold and chains, so the copy iterates in
    /// exactly this map's order. `key` must keep each key's characters.
    pub(crate) fn map_keys<K2>(&self, mut key: impl FnMut(&K) -> K2) -> JavaHashMap<V, K2>
    where
        V: Clone,
    {
        JavaHashMap {
            table: self.table.clone(),
            nodes: self
                .nodes
                .iter()
                .map(|n| Node {
                    hash: n.hash,
                    next: n.next,
                    key: key(&n.key),
                    value: n.value.clone(),
                })
                .collect(),
            threshold: self.threshold,
            treeified: self.treeified,
        }
    }
}

impl<V: Clone> JavaHashMap<V> {
    /// `new HashMap<>(Map)`.
    ///
    /// Pre-sizes the table from the source's size and then inserts the source's
    /// entries **in the source's iteration order**, which is what makes the
    /// result reproducible: the copy of a copy is still determined.
    pub fn copy_of(source: &JavaHashMap<V>) -> Self {
        Self::copy_of_entries(source.iter().map(|(k, v)| (k.clone(), v.clone())))
    }

    /// `new HashMap<>(Map)` over any map whose iteration order is already
    /// known, which is how a `HashMap` is copied out of one of the other
    /// `java.util.Map` implementations Lucene holds — see [`JavaStringMap`].
    pub fn copy_of_entries<I>(entries: I) -> Self
    where
        I: IntoIterator<Item = (String, V)>,
    {
        let entries: Vec<(String, V)> = entries.into_iter().collect();
        let size = entries.len();
        let mut copy = JavaHashMap::new();
        copy.put_map_entries(entries, size);
        copy
    }

    /// The entries as a [`std::collections::HashMap`], for the callers that
    /// only look things up and never write the map out.
    pub fn to_std(&self) -> HashMap<String, V> {
        self.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }
}

/// `new HashMap<>()` followed by one `put` per item, in the iterator's order.
///
/// This is the shape of every map Lucene builds literally — the fixtures'
/// `new HashMap<>(); map.put(...)` and the codec attribute maps alike. The
/// pre-sized copy constructor is [`JavaHashMap::copy_of`]; the two do **not**
/// produce the same iteration order, because they end up with different table
/// lengths.
impl<V> FromIterator<(String, V)> for JavaHashMap<V> {
    fn from_iter<I: IntoIterator<Item = (String, V)>>(iter: I) -> Self {
        let mut map = JavaHashMap::new();
        for (key, value) in iter {
            map.insert(key, value);
        }
        map
    }
}

impl<V> Extend<(String, V)> for JavaHashMap<V> {
    fn extend<I: IntoIterator<Item = (String, V)>>(&mut self, iter: I) {
        for (key, value) in iter {
            self.insert(key, value);
        }
    }
}

/// `AbstractMap.equals`, which compares contents and ignores iteration order.
impl<V: PartialEq, K: Borrow<str>> PartialEq for JavaHashMap<V, K> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len()
            && self
                .iter()
                .all(|(k, v)| other.get(key_str(k)).is_some_and(|other_v| other_v == v))
    }
}

impl<V: Eq, K: Borrow<str>> Eq for JavaHashMap<V, K> {}

/// `AbstractMap.toString()`: `{key=value, ...}` in iteration order.
impl<V: fmt::Display, K: fmt::Display + Borrow<str>> fmt::Display for JavaHashMap<V, K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("{")?;
        for (i, (key, value)) in self.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{key}={value}")?;
        }
        f.write_str("}")
    }
}

/// Formats like [`std::collections::HashMap`], but in Java's iteration order.
impl<V: fmt::Debug, K: fmt::Debug + Borrow<str>> fmt::Debug for JavaHashMap<V, K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl<V, K> JavaHashMap<V, K> {
    /// Consumes the map and yields its entries in iteration order, without
    /// collecting them first.
    pub(crate) fn into_entries(mut self) -> impl Iterator<Item = (K, V)> {
        self.order_storage_by_iteration();
        self.nodes.into_iter().map(|n| (n.key, n.value))
    }

    /// Consumes the map and yields its keys in iteration order.
    pub fn into_keys(mut self) -> impl Iterator<Item = K> {
        self.order_storage_by_iteration();
        self.nodes.into_iter().map(|n| n.key)
    }

    /// The keys in `keySet()` order, each with its stored `hash(key)`.
    pub(crate) fn hashed_keys(&self) -> impl Iterator<Item = (i32, &K)> {
        self.chain_iter().map(|n| (n.hash, &n.key))
    }

    /// Consumes the map, yielding its keys in `keySet()` order, each with
    /// its stored `hash(key)`.
    pub(crate) fn into_hashed_keys(mut self) -> impl Iterator<Item = (i32, K)> {
        self.order_storage_by_iteration();
        self.nodes.into_iter().map(|n| (n.hash, n.key))
    }
}

impl<V> IntoIterator for JavaHashMap<V> {
    type Item = (String, V);
    type IntoIter = std::vec::IntoIter<(String, V)>;

    /// Consumes the map and yields its entries in `HashMap.entrySet()` order.
    fn into_iter(self) -> Self::IntoIter {
        let entries: Vec<(String, V)> = self.into_entries().collect();
        entries.into_iter()
    }
}

impl<V: Clone> From<&JavaHashMap<V>> for HashMap<String, V> {
    fn from(map: &JavaHashMap<V>) -> Self {
        map.to_std()
    }
}

/// A `java.util.HashMap<Integer, V>` with Java's iteration order.
///
/// `Integer.hashCode()` is the value itself, so the bucket of key `k` is
/// `(k ^ (k >>> 16)) & (n - 1)`; everything else — lazy allocation, the load
/// factor, the resize that keeps each chain's order, `clear` keeping the table —
/// is [`JavaHashMap`]'s. Lucene keys `SegmentCommitInfo.dvUpdatesFiles` by
/// field number with such a map, and `SegmentInfos.write` writes it in this
/// order (`SegmentInfos.java:733-753`).
///
/// Like [`JavaHashMap`], a bucket that reaches the tree shape is flagged by
/// [`JavaIntHashMap::is_treeified`] and no longer ordered like Java past it.
#[derive(Clone, Debug)]
pub struct JavaIntHashMap<V> {
    table: Vec<Vec<(i32, V)>>,
    size: usize,
    threshold: i32,
    treeified: bool,
}

impl<V> Default for JavaIntHashMap<V> {
    fn default() -> Self {
        Self::new()
    }
}

/// `HashMap.hash(Object)` of an `Integer`.
fn spread_int(key: i32) -> i32 {
    key ^ ((key as u32) >> 16) as i32
}

impl<V> JavaIntHashMap<V> {
    /// `new HashMap<>()`.
    pub fn new() -> Self {
        Self {
            table: Vec::new(),
            size: 0,
            threshold: 0,
            treeified: false,
        }
    }

    /// `new HashMap<>(int initialCapacity)`.
    pub fn with_initial_capacity(initial_capacity: i32) -> Self {
        // `HashMap(int, float)`: `IllegalArgumentException("Illegal initial
        // capacity: " + initialCapacity)`.
        if initial_capacity < 0 {
            crate::store::java_nio_file::throw_unchecked(
                "java.lang.IllegalArgumentException",
                Some(&format!("Illegal initial capacity: {initial_capacity}")),
            );
        }
        Self {
            table: Vec::new(),
            size: 0,
            threshold: table_size_for(initial_capacity),
            treeified: false,
        }
    }

    /// `HashMap.newHashMap(int numMappings)`: an initial capacity of
    /// `ceil(numMappings / 0.75)`, so that many mappings fit without a resize.
    pub fn new_hash_map(num_mappings: usize) -> Self {
        Self::with_initial_capacity(
            (num_mappings as f64 / f64::from(DEFAULT_LOAD_FACTOR)).ceil() as i32,
        )
    }

    /// `HashMap.size()`.
    pub fn len(&self) -> usize {
        self.size
    }

    /// `HashMap.isEmpty()`.
    pub fn is_empty(&self) -> bool {
        self.size == 0
    }

    /// See [`JavaHashMap::is_treeified`].
    pub fn is_treeified(&self) -> bool {
        self.treeified
    }

    /// `HashMap.get(Object)`.
    pub fn get(&self, key: i32) -> Option<&V> {
        if self.table.is_empty() {
            return None;
        }
        self.table[index_for(spread_int(key), self.table.len())]
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v)
    }

    /// `HashMap.containsKey(Object)`.
    pub fn contains_key(&self, key: i32) -> bool {
        self.get(key).is_some()
    }

    /// `HashMap.put(K, V)`, returning the previous value as Java does.
    pub fn insert(&mut self, key: i32, value: V) -> Option<V> {
        if self.table.is_empty() {
            self.resize();
        }
        let n = self.table.len();
        let bucket = &mut self.table[index_for(spread_int(key), n)];
        if let Some(entry) = bucket.iter_mut().find(|(k, _)| *k == key) {
            return Some(std::mem::replace(&mut entry.1, value));
        }
        bucket.push((key, value));
        if bucket.len() > TREEIFY_THRESHOLD {
            if n < MIN_TREEIFY_CAPACITY {
                self.resize();
            } else {
                self.treeified = true;
            }
        }
        self.size += 1;
        if self.size as i32 > self.threshold {
            self.resize();
        }
        None
    }

    /// `HashMap.remove(Object)`: the bucket keeps the order of the entries
    /// left in it, and the table keeps its size.
    pub fn remove(&mut self, key: i32) -> Option<V> {
        if self.table.is_empty() {
            return None;
        }
        let n = self.table.len();
        let bucket = &mut self.table[index_for(spread_int(key), n)];
        let position = bucket.iter().position(|(k, _)| *k == key)?;
        let (_, value) = bucket.remove(position);
        self.size -= 1;
        Some(value)
    }

    /// `HashMap.clear()`, which keeps the table it has.
    pub fn clear(&mut self) {
        for bucket in self.table.iter_mut() {
            bucket.clear();
        }
        self.size = 0;
        self.treeified = false;
    }

    /// Iterates the entries in `HashMap.entrySet()` order.
    pub fn iter(&self) -> impl Iterator<Item = (i32, &V)> {
        self.table
            .iter()
            .flat_map(|bucket| bucket.iter().map(|(k, v)| (*k, v)))
    }

    /// Iterates the values in `HashMap.values()` order.
    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, v)| v)
    }

    /// `HashMap.resize()`; see [`JavaHashMap`]'s, which this mirrors.
    fn resize(&mut self) {
        let old_cap = self.table.len();
        let old_thr = self.threshold;
        let new_cap: usize;
        let mut new_thr: i32 = 0;
        if old_cap > 0 {
            if old_cap >= MAXIMUM_CAPACITY {
                self.threshold = i32::MAX;
                return;
            }
            new_cap = old_cap << 1;
            if new_cap < MAXIMUM_CAPACITY && old_cap >= DEFAULT_INITIAL_CAPACITY {
                new_thr = old_thr << 1;
            }
        } else if old_thr > 0 {
            new_cap = old_thr as usize;
        } else {
            new_cap = DEFAULT_INITIAL_CAPACITY;
            new_thr = (DEFAULT_LOAD_FACTOR * DEFAULT_INITIAL_CAPACITY as f32) as i32;
        }
        if new_thr == 0 {
            let ft = new_cap as f32 * DEFAULT_LOAD_FACTOR;
            new_thr = if new_cap < MAXIMUM_CAPACITY && ft < MAXIMUM_CAPACITY as f32 {
                ft as i32
            } else {
                i32::MAX
            };
        }
        self.threshold = new_thr;
        let old_table = std::mem::take(&mut self.table);
        let mut new_table: Vec<Vec<(i32, V)>> = Vec::with_capacity(new_cap);
        new_table.resize_with(new_cap, Vec::new);
        for bucket in old_table {
            rehash_bucket(&mut new_table, bucket, |&(key, _)| {
                index_for(spread_int(key), new_cap)
            });
        }
        self.table = new_table;
    }
}

/// A `java.util.HashMap<Long, V>` with Java's iteration order, treeified bins
/// included.
///
/// `Long.hashCode()` is `(int) (value ^ (value >>> 32))`, spread by
/// `h ^ (h >>> 16)`; the bucket is that hash modulo the table length.
/// Everything that decides the iteration order is reproduced from the JDK's
/// `java.util.HashMap` (identical in JDK 21 and 25):
///
/// * lazy allocation, the load factor and the doubling resize, which keeps the
///   order of each list bin and splits a tree bin with `TreeNode.split`;
/// * `treeifyBin` once a bin holds more than `TREEIFY_THRESHOLD` (8) nodes —
///   a resize instead while the table is shorter than `MIN_TREEIFY_CAPACITY`
///   (64);
/// * the red-black tree of a treeified bin, ordered by hash and then by
///   `Long.compareTo` (so `tieBreakOrder` is never reached), with the linked
///   list that iteration walks: `putTreeVal` links a new node right after its
///   tree parent, `treeify`, `putTreeVal` and `removeTreeNode` move the root to
///   the front of the bin (`moveRootToFront`), `removeTreeNode` unlinks the
///   node and untreeifies a tree that became too small, and `split` untreeifies
///   a half of at most `UNTREEIFY_THRESHOLD` (6) nodes;
/// * `remove` unlinking from a list bin, `clear` keeping the table, and
///   `putAll` pre-sizing.
///
/// Lucene keys `SnapshotDeletionPolicy.refCounts` and `indexCommits` by commit
/// generation with such maps, and `PersistentSnapshotDeletionPolicy.persist`
/// writes `refCounts` in this order (`PersistentSnapshotDeletionPolicy.java:176-180`).
#[derive(Clone, Debug)]
pub struct JavaLongHashMap<V> {
    table: Vec<LongBin<V>>,
    size: usize,
    threshold: i32,
}

/// One bin of a [`JavaLongHashMap`]: a plain chain, or a treeified one.
#[derive(Clone, Debug)]
enum LongBin<V> {
    /// `Node` chain, head to tail.
    List(Vec<(i64, V)>),
    /// `TreeNode` bin.
    Tree(TreeBin<V>),
}

/// The `TreeNode`s of one treeified bin, in an arena.
#[derive(Clone, Debug)]
struct TreeBin<V> {
    /// Whether this is a `ConcurrentHashMap.TreeBin`, whose red-black tree is
    /// that of `HashMap.TreeNode` and whose linked list is not: it never moves
    /// the root to the front, and `putTreeVal` links a new node at the head.
    concurrent: bool,
    nodes: Vec<Option<TreeNode<V>>>,
    /// `tab[index]`: the head of the bin's linked list.
    first: Option<usize>,
}

/// `HashMap.TreeNode`: the tree links and the linked-list links.
#[derive(Clone, Debug)]
struct TreeNode<V> {
    hash: i32,
    key: i64,
    value: V,
    parent: Option<usize>,
    left: Option<usize>,
    right: Option<usize>,
    prev: Option<usize>,
    next: Option<usize>,
    red: bool,
}

/// `HashMap.UNTREEIFY_THRESHOLD`.
const UNTREEIFY_THRESHOLD: usize = 6;

impl<V> Default for JavaLongHashMap<V> {
    fn default() -> Self {
        Self::new()
    }
}

/// `HashMap.hash(Object)` of a `Long`: `Long.hashCode()` spread.
fn spread_long(key: i64) -> i32 {
    let h = (key ^ ((key as u64) >> 32) as i64) as i32;
    h ^ ((h as u32) >> 16) as i32
}

/// `ConcurrentHashMap.spread(int)` of a `Long`: [`spread_long`] without the
/// sign bit (`HASH_BITS`), which the special nodes use.
fn spread_long_concurrent(key: i64) -> i32 {
    spread_long(key) & i32::MAX
}

/// The `dir` of `treeify` and `putTreeVal` for a key `(h, k)` against a node
/// `(ph, pk)`: by hash, then by `Long.compareTo`. Distinct `Long`s never compare
/// equal, so `tieBreakOrder` is never consulted.
fn tree_dir(h: i32, k: i64, ph: i32, pk: i64) -> i32 {
    if ph > h {
        -1
    } else if ph < h {
        1
    } else {
        match k.cmp(&pk) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Greater => 1,
            std::cmp::Ordering::Equal => 0,
        }
    }
}

impl<V> TreeBin<V> {
    fn node(&self, i: usize) -> &TreeNode<V> {
        self.nodes[i]
            .as_ref()
            .expect("INVARIANT: a linked tree node is live")
    }

    fn node_mut(&mut self, i: usize) -> &mut TreeNode<V> {
        self.nodes[i]
            .as_mut()
            .expect("INVARIANT: a linked tree node is live")
    }

    /// The entries in linked-list order, from `tab[index]`.
    fn list_order(&self) -> Vec<usize> {
        let mut out = Vec::new();
        let mut at = self.first;
        while let Some(i) = at {
            out.push(i);
            at = self.node(i).next;
        }
        out
    }

    /// `TreeNode.root()`.
    fn root_of(&self, mut i: usize) -> usize {
        while let Some(p) = self.node(i).parent {
            i = p;
        }
        i
    }

    /// The hash the nodes of this bin hold for `key`.
    fn hash(&self, key: i64) -> i32 {
        if self.concurrent {
            spread_long_concurrent(key)
        } else {
            spread_long(key)
        }
    }

    /// Builds a bin from a list chain and treeifies it:
    /// `treeifyBin`'s relinking followed by `TreeNode.treeify`, or by
    /// `new ConcurrentHashMap.TreeBin(TreeNode)`.
    fn from_list(entries: Vec<(i64, V)>, concurrent: bool) -> Self {
        let n = entries.len();
        let nodes = entries
            .into_iter()
            .enumerate()
            .map(|(i, (key, value))| {
                Some(TreeNode {
                    hash: if concurrent {
                        spread_long_concurrent(key)
                    } else {
                        spread_long(key)
                    },
                    key,
                    value,
                    parent: None,
                    left: None,
                    right: None,
                    prev: i.checked_sub(1),
                    next: (i + 1 < n).then_some(i + 1),
                    red: false,
                })
            })
            .collect();
        let mut bin = Self {
            concurrent,
            nodes,
            first: (n > 0).then_some(0),
        };
        bin.treeify();
        bin
    }

    /// `TreeNode.treeify(tab)`: builds the tree over the list, in list order,
    /// then moves the root to the front.
    fn treeify(&mut self) {
        let mut root: Option<usize> = None;
        let mut at = self.first;
        while let Some(x) = at {
            at = self.node(x).next;
            {
                let node = self.node_mut(x);
                node.left = None;
                node.right = None;
            }
            match root {
                None => {
                    let node = self.node_mut(x);
                    node.parent = None;
                    node.red = false;
                    root = Some(x);
                }
                Some(r) => {
                    let (h, k) = (self.node(x).hash, self.node(x).key);
                    let mut p = r;
                    loop {
                        let dir = tree_dir(h, k, self.node(p).hash, self.node(p).key);
                        let xp = p;
                        let child = if dir <= 0 {
                            self.node(p).left
                        } else {
                            self.node(p).right
                        };
                        match child {
                            Some(c) => p = c,
                            None => {
                                self.node_mut(x).parent = Some(xp);
                                if dir <= 0 {
                                    self.node_mut(xp).left = Some(x);
                                } else {
                                    self.node_mut(xp).right = Some(x);
                                }
                                root = Some(self.balance_insertion(r, x));
                                break;
                            }
                        }
                    }
                }
            }
        }
        if let Some(r) = root {
            self.move_root_to_front(r);
        }
    }

    /// `TreeNode.moveRootToFront(tab, root)`, which a
    /// `ConcurrentHashMap.TreeBin` does not have.
    fn move_root_to_front(&mut self, root: usize) {
        if self.concurrent {
            return;
        }
        let first = self.first;
        if Some(root) != first {
            self.first = Some(root);
            let rp = self.node(root).prev;
            let rn = self.node(root).next;
            if let Some(rn) = rn {
                self.node_mut(rn).prev = rp;
            }
            if let Some(rp) = rp {
                self.node_mut(rp).next = rn;
            }
            if let Some(first) = first {
                self.node_mut(first).prev = Some(root);
            }
            let node = self.node_mut(root);
            node.next = first;
            node.prev = None;
        }
    }

    /// `TreeNode.find(h, k, kc)` from `p`.
    fn find(&self, mut p: Option<usize>, h: i32, k: i64) -> Option<usize> {
        while let Some(i) = p {
            let node = self.node(i);
            let (pl, pr) = (node.left, node.right);
            if node.hash > h {
                p = pl;
            } else if node.hash < h {
                p = pr;
            } else if node.key == k {
                return Some(i);
            } else if pl.is_none() {
                p = pr;
            } else if pr.is_none() {
                p = pl;
            } else {
                p = if k < node.key { pl } else { pr };
            }
        }
        None
    }

    /// `TreeNode.putTreeVal`: returns the existing node of `key`, or links a
    /// new one after its tree parent — at the head of the list in a
    /// `ConcurrentHashMap.TreeBin` — and rebalances.
    fn put_tree_val(&mut self, key: i64, value: V) -> Result<(), (usize, V)> {
        let h = self.hash(key);
        let first = self.first.expect("INVARIANT: a tree bin is never empty");
        let root = self.root_of(first);
        let mut p = root;
        loop {
            let (ph, pk) = (self.node(p).hash, self.node(p).key);
            if ph == h && pk == key {
                return Err((p, value));
            }
            let dir = tree_dir(h, key, ph, pk);
            let xp = p;
            let child = if dir <= 0 {
                self.node(p).left
            } else {
                self.node(p).right
            };
            match child {
                Some(c) => p = c,
                None => {
                    let (prev, next) = if self.concurrent {
                        (None, Some(first))
                    } else {
                        (Some(xp), self.node(xp).next)
                    };
                    let x = self.nodes.len();
                    self.nodes.push(Some(TreeNode {
                        hash: h,
                        key,
                        value,
                        parent: Some(xp),
                        left: None,
                        right: None,
                        prev,
                        next,
                        red: false,
                    }));
                    if dir <= 0 {
                        self.node_mut(xp).left = Some(x);
                    } else {
                        self.node_mut(xp).right = Some(x);
                    }
                    match prev {
                        Some(prev) => self.node_mut(prev).next = Some(x),
                        None => self.first = Some(x),
                    }
                    if let Some(next) = next {
                        self.node_mut(next).prev = Some(x);
                    }
                    let root = self.balance_insertion(root, x);
                    self.move_root_to_front(root);
                    return Ok(());
                }
            }
        }
    }

    /// `TreeNode.removeTreeNode(map, tab, movable = true)`. Returns the
    /// removed value, and whether the bin must be untreeified ("too small").
    fn remove_tree_node(&mut self, this: usize) -> (V, bool) {
        let first = self.first.expect("INVARIANT: a tree bin is never empty");
        let succ = self.node(this).next;
        let pred = self.node(this).prev;
        let mut first_now = Some(first);
        match pred {
            None => {
                self.first = succ;
                first_now = succ;
            }
            Some(pred) => self.node_mut(pred).next = succ,
        }
        if let Some(succ) = succ {
            self.node_mut(succ).prev = pred;
        }
        let Some(first_now) = first_now else {
            let removed = self.nodes[this].take().expect("INVARIANT: live").value;
            return (removed, false);
        };
        let mut root = first_now;
        if self.node(root).parent.is_some() {
            root = self.root_of(root);
        }
        let too_small = {
            let r = self.node(root);
            r.right.is_none()
                || match r.left {
                    None => true,
                    Some(rl) => self.node(rl).left.is_none(),
                }
        };
        if too_small {
            let removed = self.nodes[this].take().expect("INVARIANT: live").value;
            return (removed, true);
        }
        let p = this;
        let pl = self.node(p).left;
        let pr = self.node(p).right;
        let replacement;
        if let (Some(pl), Some(pr)) = (pl, pr) {
            let mut s = pr;
            while let Some(sl) = self.node(s).left {
                s = sl;
            }
            let c = self.node(s).red;
            let pred_red = self.node(p).red;
            self.node_mut(s).red = pred_red;
            self.node_mut(p).red = c;
            let sr = self.node(s).right;
            let pp = self.node(p).parent;
            if s == pr {
                self.node_mut(p).parent = Some(s);
                self.node_mut(s).right = Some(p);
            } else {
                let sp = self.node(s).parent;
                self.node_mut(p).parent = sp;
                if let Some(sp) = sp {
                    if self.node(sp).left == Some(s) {
                        self.node_mut(sp).left = Some(p);
                    } else {
                        self.node_mut(sp).right = Some(p);
                    }
                }
                self.node_mut(s).right = Some(pr);
                self.node_mut(pr).parent = Some(s);
            }
            self.node_mut(p).left = None;
            self.node_mut(p).right = sr;
            if let Some(sr) = sr {
                self.node_mut(sr).parent = Some(p);
            }
            self.node_mut(s).left = Some(pl);
            self.node_mut(pl).parent = Some(s);
            self.node_mut(s).parent = pp;
            match pp {
                None => root = s,
                Some(pp) => {
                    if self.node(pp).left == Some(p) {
                        self.node_mut(pp).left = Some(s);
                    } else {
                        self.node_mut(pp).right = Some(s);
                    }
                }
            }
            replacement = sr.unwrap_or(p);
        } else if let Some(pl) = pl {
            replacement = pl;
        } else if let Some(pr) = pr {
            replacement = pr;
        } else {
            replacement = p;
        }
        if replacement != p {
            let pp = self.node(p).parent;
            self.node_mut(replacement).parent = pp;
            match pp {
                None => {
                    root = replacement;
                    self.node_mut(replacement).red = false;
                }
                Some(pp) => {
                    if self.node(pp).left == Some(p) {
                        self.node_mut(pp).left = Some(replacement);
                    } else {
                        self.node_mut(pp).right = Some(replacement);
                    }
                }
            }
            let node = self.node_mut(p);
            node.left = None;
            node.right = None;
            node.parent = None;
        }
        let r = if self.node(p).red {
            root
        } else {
            self.balance_deletion(root, Some(replacement))
        };
        if replacement == p {
            // detach
            let pp = self.node(p).parent;
            self.node_mut(p).parent = None;
            if let Some(pp) = pp {
                if self.node(pp).left == Some(p) {
                    self.node_mut(pp).left = None;
                } else if self.node(pp).right == Some(p) {
                    self.node_mut(pp).right = None;
                }
            }
        }
        self.move_root_to_front(r);
        let removed = self.nodes[this].take().expect("INVARIANT: live").value;
        (removed, false)
    }

    /// `TreeNode.untreeify(map)`: the list, in order.
    fn untreeify(self) -> Vec<(i64, V)> {
        let order = self.list_order();
        let mut nodes = self.nodes;
        order
            .into_iter()
            .map(|i| {
                let node = nodes[i].take().expect("INVARIANT: live");
                (node.key, node.value)
            })
            .collect()
    }

    /// `TreeNode.rotateLeft(root, p)`.
    fn rotate_left(&mut self, mut root: usize, p: usize) -> usize {
        if let Some(r) = self.node(p).right {
            let rl = self.node(r).left;
            self.node_mut(p).right = rl;
            if let Some(rl) = rl {
                self.node_mut(rl).parent = Some(p);
            }
            let pp = self.node(p).parent;
            self.node_mut(r).parent = pp;
            match pp {
                None => {
                    root = r;
                    self.node_mut(r).red = false;
                }
                Some(pp) => {
                    if self.node(pp).left == Some(p) {
                        self.node_mut(pp).left = Some(r);
                    } else {
                        self.node_mut(pp).right = Some(r);
                    }
                }
            }
            self.node_mut(r).left = Some(p);
            self.node_mut(p).parent = Some(r);
        }
        root
    }

    /// `TreeNode.rotateRight(root, p)`.
    fn rotate_right(&mut self, mut root: usize, p: usize) -> usize {
        if let Some(l) = self.node(p).left {
            let lr = self.node(l).right;
            self.node_mut(p).left = lr;
            if let Some(lr) = lr {
                self.node_mut(lr).parent = Some(p);
            }
            let pp = self.node(p).parent;
            self.node_mut(l).parent = pp;
            match pp {
                None => {
                    root = l;
                    self.node_mut(l).red = false;
                }
                Some(pp) => {
                    if self.node(pp).right == Some(p) {
                        self.node_mut(pp).right = Some(l);
                    } else {
                        self.node_mut(pp).left = Some(l);
                    }
                }
            }
            self.node_mut(l).right = Some(p);
            self.node_mut(p).parent = Some(l);
        }
        root
    }

    fn is_red(&self, i: Option<usize>) -> bool {
        i.is_some_and(|i| self.node(i).red)
    }

    /// `TreeNode.balanceInsertion(root, x)`.
    fn balance_insertion(&mut self, mut root: usize, mut x: usize) -> usize {
        self.node_mut(x).red = true;
        loop {
            let Some(mut xp) = self.node(x).parent else {
                self.node_mut(x).red = false;
                return x;
            };
            if !self.node(xp).red {
                return root;
            }
            let Some(mut xpp) = self.node(xp).parent else {
                return root;
            };
            let xppl = self.node(xpp).left;
            if Some(xp) == xppl {
                let xppr = self.node(xpp).right;
                if self.is_red(xppr) {
                    self.node_mut(xppr.expect("INVARIANT: a red node has a parent"))
                        .red = false;
                    self.node_mut(xp).red = false;
                    self.node_mut(xpp).red = true;
                    x = xpp;
                } else {
                    let mut xp_opt = Some(xp);
                    let mut xpp_opt = Some(xpp);
                    if Some(x) == self.node(xp).right {
                        x = xp;
                        root = self.rotate_left(root, x);
                        xp_opt = self.node(x).parent;
                        xpp_opt = xp_opt.and_then(|xp| self.node(xp).parent);
                    }
                    if let Some(xp2) = xp_opt {
                        xp = xp2;
                        self.node_mut(xp).red = false;
                        if let Some(xpp2) = xpp_opt {
                            xpp = xpp2;
                            self.node_mut(xpp).red = true;
                            root = self.rotate_right(root, xpp);
                        }
                    }
                }
            } else if self.is_red(xppl) {
                self.node_mut(xppl.expect("INVARIANT: a red node has a parent"))
                    .red = false;
                self.node_mut(xp).red = false;
                self.node_mut(xpp).red = true;
                x = xpp;
            } else {
                let mut xp_opt = Some(xp);
                let mut xpp_opt = Some(xpp);
                if Some(x) == self.node(xp).left {
                    x = xp;
                    root = self.rotate_right(root, x);
                    xp_opt = self.node(x).parent;
                    xpp_opt = xp_opt.and_then(|xp| self.node(xp).parent);
                }
                if let Some(xp2) = xp_opt {
                    xp = xp2;
                    self.node_mut(xp).red = false;
                    if let Some(xpp2) = xpp_opt {
                        xpp = xpp2;
                        self.node_mut(xpp).red = true;
                        root = self.rotate_left(root, xpp);
                    }
                }
            }
        }
    }

    /// `TreeNode.balanceDeletion(root, x)`.
    fn balance_deletion(&mut self, mut root: usize, mut x: Option<usize>) -> usize {
        loop {
            let Some(xi) = x else {
                return root;
            };
            if xi == root {
                return root;
            }
            let Some(mut xp) = self.node(xi).parent else {
                self.node_mut(xi).red = false;
                return xi;
            };
            if self.node(xi).red {
                self.node_mut(xi).red = false;
                return root;
            }
            let xpl = self.node(xp).left;
            if xpl == Some(xi) {
                let mut xpr = self.node(xp).right;
                let mut xp_opt = Some(xp);
                if self.is_red(xpr) {
                    self.node_mut(xpr.expect("INVARIANT: a red node has a parent"))
                        .red = false;
                    self.node_mut(xp).red = true;
                    root = self.rotate_left(root, xp);
                    xp_opt = self.node(xi).parent;
                    xpr = xp_opt.and_then(|xp| self.node(xp).right);
                }
                match xpr {
                    None => x = xp_opt,
                    Some(xpr_i) => {
                        let sl = self.node(xpr_i).left;
                        let sr = self.node(xpr_i).right;
                        if !self.is_red(sr) && !self.is_red(sl) {
                            self.node_mut(xpr_i).red = true;
                            x = xp_opt;
                        } else {
                            let mut xpr2 = Some(xpr_i);
                            if !self.is_red(sr) {
                                if let Some(sl) = sl {
                                    self.node_mut(sl).red = false;
                                }
                                self.node_mut(xpr_i).red = true;
                                root = self.rotate_right(root, xpr_i);
                                xp_opt = self.node(xi).parent;
                                xpr2 = xp_opt.and_then(|xp| self.node(xp).right);
                            }
                            if let Some(xpr2) = xpr2 {
                                let red = xp_opt.is_some_and(|xp| self.node(xp).red);
                                self.node_mut(xpr2).red = red;
                                if let Some(sr) = self.node(xpr2).right {
                                    self.node_mut(sr).red = false;
                                }
                            }
                            if let Some(xp2) = xp_opt {
                                xp = xp2;
                                self.node_mut(xp).red = false;
                                root = self.rotate_left(root, xp);
                            }
                            x = Some(root);
                        }
                    }
                }
            } else {
                let mut xpl = xpl;
                let mut xp_opt = Some(xp);
                if self.is_red(xpl) {
                    self.node_mut(xpl.expect("INVARIANT: a red node has a parent"))
                        .red = false;
                    self.node_mut(xp).red = true;
                    root = self.rotate_right(root, xp);
                    xp_opt = self.node(xi).parent;
                    xpl = xp_opt.and_then(|xp| self.node(xp).left);
                }
                match xpl {
                    None => x = xp_opt,
                    Some(xpl_i) => {
                        let sl = self.node(xpl_i).left;
                        let sr = self.node(xpl_i).right;
                        if !self.is_red(sl) && !self.is_red(sr) {
                            self.node_mut(xpl_i).red = true;
                            x = xp_opt;
                        } else {
                            let mut xpl2 = Some(xpl_i);
                            if !self.is_red(sl) {
                                if let Some(sr) = sr {
                                    self.node_mut(sr).red = false;
                                }
                                self.node_mut(xpl_i).red = true;
                                root = self.rotate_left(root, xpl_i);
                                xp_opt = self.node(xi).parent;
                                xpl2 = xp_opt.and_then(|xp| self.node(xp).left);
                            }
                            if let Some(xpl2) = xpl2 {
                                let red = xp_opt.is_some_and(|xp| self.node(xp).red);
                                self.node_mut(xpl2).red = red;
                                if let Some(sl) = self.node(xpl2).left {
                                    self.node_mut(sl).red = false;
                                }
                            }
                            if let Some(xp2) = xp_opt {
                                xp = xp2;
                                self.node_mut(xp).red = false;
                                root = self.rotate_right(root, xp);
                            }
                            x = Some(root);
                        }
                    }
                }
            }
        }
    }
}

impl<V> LongBin<V> {
    /// The entries in iteration order.
    fn entries(&self) -> Vec<(i64, &V)> {
        match self {
            Self::List(entries) => entries.iter().map(|(k, v)| (*k, v)).collect(),
            Self::Tree(tree) => tree
                .list_order()
                .into_iter()
                .map(|i| {
                    let node = tree.node(i);
                    (node.key, &node.value)
                })
                .collect(),
        }
    }

    /// `TreeNode.split(map, tab, index, bit)`: relinks into lo and hi lists
    /// preserving order; a half of at most `UNTREEIFY_THRESHOLD` nodes is
    /// untreeified, a larger one is treeified again unless every node stayed
    /// on its side, in which case the tree is kept as it is. The tree branch of
    /// `ConcurrentHashMap.transfer` splits the same way.
    fn split(tree: TreeBin<V>, bit: usize) -> (Self, Self) {
        let concurrent = tree.concurrent;
        let mut lo: Vec<(i64, V)> = Vec::new();
        let mut hi: Vec<(i64, V)> = Vec::new();
        let order = tree.list_order();
        let all_lo = order
            .iter()
            .all(|&i| (tree.node(i).hash as u32 as usize) & bit == 0);
        let all_hi = order
            .iter()
            .all(|&i| (tree.node(i).hash as u32 as usize) & bit != 0);
        let count = order.len();
        if (all_lo || all_hi) && count > UNTREEIFY_THRESHOLD {
            // `else is already treeified`: the same nodes, list and tree.
            let kept = LongBin::Tree(tree);
            let empty = LongBin::List(Vec::new());
            return if all_lo { (kept, empty) } else { (empty, kept) };
        }
        let mut nodes = tree.nodes;
        for i in order {
            let node = nodes[i].take().expect("INVARIANT: live");
            if (node.hash as u32 as usize) & bit == 0 {
                lo.push((node.key, node.value));
            } else {
                hi.push((node.key, node.value));
            }
        }
        let rebuild = |entries: Vec<(i64, V)>| {
            if entries.len() <= UNTREEIFY_THRESHOLD {
                LongBin::List(entries)
            } else {
                LongBin::Tree(TreeBin::from_list(entries, concurrent))
            }
        };
        (rebuild(lo), rebuild(hi))
    }
}

impl<V> JavaLongHashMap<V> {
    /// `new HashMap<>()`.
    pub fn new() -> Self {
        Self {
            table: Vec::new(),
            size: 0,
            threshold: 0,
        }
    }

    /// `HashMap.size()`.
    pub fn len(&self) -> usize {
        self.size
    }

    /// `HashMap.isEmpty()`.
    pub fn is_empty(&self) -> bool {
        self.size == 0
    }

    /// The current table length, or 0 while the table is unallocated.
    pub fn table_length(&self) -> usize {
        self.table.len()
    }

    /// Whether the bin `key` falls in is treeified.
    pub fn is_treeified_at(&self, key: i64) -> bool {
        !self.table.is_empty()
            && matches!(
                self.table[index_for(spread_long(key), self.table.len())],
                LongBin::Tree(_)
            )
    }

    /// `HashMap.get(Object)`.
    pub fn get(&self, key: i64) -> Option<&V> {
        if self.table.is_empty() {
            return None;
        }
        match &self.table[index_for(spread_long(key), self.table.len())] {
            LongBin::List(entries) => entries.iter().find(|(k, _)| *k == key).map(|(_, v)| v),
            LongBin::Tree(tree) => {
                let root = tree.root_of(tree.first?);
                tree.find(Some(root), spread_long(key), key)
                    .map(|i| &tree.node(i).value)
            }
        }
    }

    /// `HashMap.containsKey(Object)`.
    pub fn contains_key(&self, key: i64) -> bool {
        self.get(key).is_some()
    }

    /// `HashMap.put(K, V)` — `putVal` — returning the previous value.
    pub fn insert(&mut self, key: i64, value: V) -> Option<V> {
        if self.table.is_empty() {
            self.resize();
        }
        let n = self.table.len();
        let index = index_for(spread_long(key), n);
        let treeify = match &mut self.table[index] {
            LongBin::Tree(tree) => match tree.put_tree_val(key, value) {
                Ok(()) => false,
                Err((existing, value)) => {
                    return Some(std::mem::replace(&mut tree.node_mut(existing).value, value));
                }
            },
            LongBin::List(entries) => {
                if let Some(entry) = entries.iter_mut().find(|(k, _)| *k == key) {
                    return Some(std::mem::replace(&mut entry.1, value));
                }
                entries.push((key, value));
                // `binCount >= TREEIFY_THRESHOLD - 1`: the bin now holds more
                // than `TREEIFY_THRESHOLD` nodes.
                entries.len() > TREEIFY_THRESHOLD
            }
        };
        if treeify {
            self.treeify_bin(index);
        }
        self.size += 1;
        if self.size as i32 > self.threshold {
            self.resize();
        }
        None
    }

    /// `HashMap.treeifyBin(tab, hash)`: a resize while the table is shorter
    /// than `MIN_TREEIFY_CAPACITY`, otherwise the bin becomes a tree.
    fn treeify_bin(&mut self, index: usize) {
        if self.table.len() < MIN_TREEIFY_CAPACITY {
            self.resize();
        } else {
            let bin = std::mem::replace(&mut self.table[index], LongBin::List(Vec::new()));
            self.table[index] = match bin {
                LongBin::List(entries) => LongBin::Tree(TreeBin::from_list(entries, false)),
                tree => tree,
            };
        }
    }

    /// `HashMap.remove(Object)` — `removeNode(..., movable = true)`.
    pub fn remove(&mut self, key: i64) -> Option<V> {
        if self.table.is_empty() {
            return None;
        }
        let n = self.table.len();
        let index = index_for(spread_long(key), n);
        let removed = match &mut self.table[index] {
            LongBin::List(entries) => {
                let position = entries.iter().position(|(k, _)| *k == key)?;
                entries.remove(position).1
            }
            LongBin::Tree(tree) => {
                let first = tree.first?;
                let node = if tree.node(first).key == key {
                    first
                } else {
                    let root = tree.root_of(first);
                    tree.find(Some(root), spread_long(key), key)?
                };
                let (value, too_small) = tree.remove_tree_node(node);
                if too_small || tree.first.is_none() {
                    let bin = std::mem::replace(&mut self.table[index], LongBin::List(Vec::new()));
                    if let LongBin::Tree(tree) = bin {
                        self.table[index] = LongBin::List(tree.untreeify());
                    }
                }
                value
            }
        };
        self.size -= 1;
        Some(removed)
    }

    /// `HashMap.clear()`, which keeps the table it has.
    pub fn clear(&mut self) {
        for bin in self.table.iter_mut() {
            *bin = LongBin::List(Vec::new());
        }
        self.size = 0;
    }

    /// Iterates the entries in `HashMap.entrySet()` order.
    pub fn iter(&self) -> impl Iterator<Item = (i64, &V)> {
        self.table.iter().flat_map(|bin| bin.entries())
    }

    /// Iterates the values in `HashMap.values()` order.
    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, v)| v)
    }

    /// `HashMap.putAll(Map)`: `putMapEntries` pre-sizes an unallocated table
    /// from the source's size (or doubles an allocated one until it fits),
    /// then inserts the entries in the source's iteration order.
    pub fn put_all<I>(&mut self, entries: I)
    where
        I: IntoIterator<Item = (i64, V)>,
        I::IntoIter: ExactSizeIterator,
    {
        let entries = entries.into_iter();
        let size = entries.len();
        if size == 0 {
            return;
        }
        if self.table.is_empty() {
            let dt = (size as f64 / DEFAULT_LOAD_FACTOR as f64).ceil();
            let t = if dt < MAXIMUM_CAPACITY as f64 {
                dt as i32
            } else {
                MAXIMUM_CAPACITY as i32
            };
            if t > self.threshold {
                self.threshold = table_size_for(t);
            }
        } else {
            while size as i32 > self.threshold && self.table.len() < MAXIMUM_CAPACITY {
                self.resize();
            }
        }
        for (key, value) in entries {
            self.insert(key, value);
        }
    }

    /// `HashMap.resize()`: list bins keep their order when split; tree bins
    /// split with `TreeNode.split`.
    fn resize(&mut self) {
        let old_cap = self.table.len();
        let old_thr = self.threshold;
        let new_cap: usize;
        let mut new_thr: i32 = 0;
        if old_cap > 0 {
            if old_cap >= MAXIMUM_CAPACITY {
                self.threshold = i32::MAX;
                return;
            }
            new_cap = old_cap << 1;
            if new_cap < MAXIMUM_CAPACITY && old_cap >= DEFAULT_INITIAL_CAPACITY {
                new_thr = old_thr << 1;
            }
        } else if old_thr > 0 {
            new_cap = old_thr as usize;
        } else {
            new_cap = DEFAULT_INITIAL_CAPACITY;
            new_thr = (DEFAULT_LOAD_FACTOR * DEFAULT_INITIAL_CAPACITY as f32) as i32;
        }
        if new_thr == 0 {
            let ft = new_cap as f32 * DEFAULT_LOAD_FACTOR;
            new_thr = if new_cap < MAXIMUM_CAPACITY && ft < MAXIMUM_CAPACITY as f32 {
                ft as i32
            } else {
                i32::MAX
            };
        }
        self.threshold = new_thr;
        let old_table = std::mem::take(&mut self.table);
        let mut new_table: Vec<LongBin<V>> = Vec::with_capacity(new_cap);
        new_table.resize_with(new_cap, || LongBin::List(Vec::new()));
        for (j, bin) in old_table.into_iter().enumerate() {
            match bin {
                LongBin::List(entries) => {
                    // preserve order
                    for (key, value) in entries {
                        if let LongBin::List(target) =
                            &mut new_table[index_for(spread_long(key), new_cap)]
                        {
                            target.push((key, value));
                        }
                    }
                }
                LongBin::Tree(tree) => {
                    let (lo, hi) = LongBin::split(tree, old_cap);
                    new_table[j] = lo;
                    new_table[j + old_cap] = hi;
                }
            }
        }
        self.table = new_table;
    }
}

/// A `java.util.concurrent.ConcurrentHashMap<Long, V>` with Java's iteration
/// order, treeified bins included, for a map that one thread at a time changes.
///
/// The buckets are those of [`JavaLongHashMap`]. The order differs from it where
/// the JDK's classes differ (`ConcurrentHashMap`, identical in JDK 21 and 25):
///
/// * `addCount` resizes when the size *reaches* three quarters of the table,
///   where `HashMap` resizes when it exceeds them;
/// * `transfer` keeps the last run of nodes that go to the same half of the
///   table and puts each earlier node *in front* of its half, where `HashMap`
///   keeps the order of both halves;
/// * `treeifyBin` in a table shorter than `MIN_TREEIFY_CAPACITY` calls
///   `tryPresize`, which makes the table eight times as long, where `HashMap`
///   doubles it;
/// * `TreeBin` puts each new node at the head of its list and never moves the
///   root to the front.
///
/// The map has no lock of its own: a caller that shares it takes one.
///
/// Lucene keeps the searchers of `SearcherLifetimeManager` in such a map and
/// closes them in this order (`SearcherLifetimeManager.java:123, 277`).
#[derive(Clone, Debug)]
pub struct JavaConcurrentLongHashMap<V> {
    table: Vec<LongBin<V>>,
    size: usize,
    /// `sizeCtl`: the size at which the table is resized.
    size_ctl: usize,
}

impl<V> Default for JavaConcurrentLongHashMap<V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<V> JavaConcurrentLongHashMap<V> {
    /// `new ConcurrentHashMap<>()`.
    pub fn new() -> Self {
        Self {
            table: Vec::new(),
            size: 0,
            size_ctl: 0,
        }
    }

    /// `ConcurrentHashMap.size()`.
    pub fn len(&self) -> usize {
        self.size
    }

    /// `ConcurrentHashMap.isEmpty()`.
    pub fn is_empty(&self) -> bool {
        self.size == 0
    }

    /// Whether the bin `key` falls in is treeified.
    pub fn is_treeified_at(&self, key: i64) -> bool {
        !self.table.is_empty()
            && matches!(
                self.table[index_for(spread_long_concurrent(key), self.table.len())],
                LongBin::Tree(_)
            )
    }

    /// `ConcurrentHashMap.get(Object)`.
    pub fn get(&self, key: i64) -> Option<&V> {
        if self.table.is_empty() {
            return None;
        }
        let hash = spread_long_concurrent(key);
        match &self.table[index_for(hash, self.table.len())] {
            LongBin::List(entries) => entries.iter().find(|(k, _)| *k == key).map(|(_, v)| v),
            LongBin::Tree(tree) => {
                let root = tree.root_of(tree.first?);
                tree.find(Some(root), hash, key)
                    .map(|i| &tree.node(i).value)
            }
        }
    }

    /// `ConcurrentHashMap.put(K, V)` — `putVal` and `addCount` — returning the
    /// previous value.
    pub fn insert(&mut self, key: i64, value: V) -> Option<V> {
        if self.table.is_empty() {
            // `initTable`
            self.table
                .resize_with(DEFAULT_INITIAL_CAPACITY, || LongBin::List(Vec::new()));
            self.size_ctl = DEFAULT_INITIAL_CAPACITY - (DEFAULT_INITIAL_CAPACITY >> 2);
        }
        let index = index_for(spread_long_concurrent(key), self.table.len());
        // The nodes `putVal` passed, the last of them included.
        let (bin_count, previous) = match &mut self.table[index] {
            LongBin::List(entries) => match entries.iter().position(|(k, _)| *k == key) {
                Some(at) => (at + 1, Some(std::mem::replace(&mut entries[at].1, value))),
                None => {
                    entries.push((key, value));
                    (entries.len() - 1, None)
                }
            },
            LongBin::Tree(tree) => match tree.put_tree_val(key, value) {
                Ok(()) => (2, None),
                Err((existing, value)) => (
                    2,
                    Some(std::mem::replace(&mut tree.node_mut(existing).value, value)),
                ),
            },
        };
        if bin_count >= TREEIFY_THRESHOLD {
            self.treeify_bin(index);
        }
        if previous.is_none() {
            self.size += 1;
            while self.size >= self.size_ctl && self.table.len() < MAXIMUM_CAPACITY {
                self.transfer();
            }
        }
        previous
    }

    /// `ConcurrentHashMap.treeifyBin(tab, index)`.
    fn treeify_bin(&mut self, index: usize) {
        let n = self.table.len();
        if n < MIN_TREEIFY_CAPACITY {
            // `tryPresize(n << 1)`
            let size = (n << 1) as i32;
            let capacity = table_size_for(size + (size >> 1) + 1) as usize;
            while capacity > self.size_ctl && self.table.len() < MAXIMUM_CAPACITY {
                self.transfer();
            }
        } else if let LongBin::List(entries) = &mut self.table[index] {
            let entries = std::mem::take(entries);
            self.table[index] = LongBin::Tree(TreeBin::from_list(entries, true));
        }
    }

    /// `ConcurrentHashMap.transfer(tab, nextTab)`: moves every bin to a table
    /// of twice the length.
    fn transfer(&mut self) {
        let n = self.table.len();
        let old_table = std::mem::take(&mut self.table);
        self.table.resize_with(n << 1, || LongBin::List(Vec::new()));
        for (i, bin) in old_table.into_iter().enumerate() {
            let (lo, hi) = match bin {
                LongBin::List(entries) => Self::split_list(entries, n),
                LongBin::Tree(tree) => LongBin::split(tree, n),
            };
            self.table[i] = lo;
            self.table[i + n] = hi;
        }
        self.size_ctl = (n << 1) - (n >> 1);
    }

    /// The list branch of `transfer`: the last run of nodes with the same `bit`
    /// is reused as it is, and each node before it goes to the head of its half.
    fn split_list(mut entries: Vec<(i64, V)>, bit: usize) -> (LongBin<V>, LongBin<V>) {
        let is_hi = |key: i64| (spread_long_concurrent(key) as usize) & bit != 0;
        let Some(&(last, _)) = entries.last() else {
            return (LongBin::List(Vec::new()), LongBin::List(Vec::new()));
        };
        let run_is_hi = is_hi(last);
        let last_run = entries
            .iter()
            .rposition(|(key, _)| is_hi(*key) != run_is_hi)
            .map_or(0, |at| at + 1);
        let run = entries.split_off(last_run);
        let (mut hi, mut lo): (Vec<_>, Vec<_>) =
            entries.into_iter().rev().partition(|(key, _)| is_hi(*key));
        if run_is_hi {
            hi.extend(run);
        } else {
            lo.extend(run);
        }
        (LongBin::List(lo), LongBin::List(hi))
    }

    /// `ConcurrentHashMap.remove(Object)` — `replaceNode`.
    pub fn remove(&mut self, key: i64) -> Option<V> {
        if self.table.is_empty() {
            return None;
        }
        let hash = spread_long_concurrent(key);
        let index = index_for(hash, self.table.len());
        let (removed, untreeify) = match &mut self.table[index] {
            LongBin::List(entries) => {
                let position = entries.iter().position(|(k, _)| *k == key)?;
                (entries.remove(position).1, false)
            }
            LongBin::Tree(tree) => {
                let root = tree.root_of(tree.first?);
                let node = tree.find(Some(root), hash, key)?;
                let (value, too_small) = tree.remove_tree_node(node);
                (value, too_small || tree.first.is_none())
            }
        };
        if untreeify {
            let bin = std::mem::replace(&mut self.table[index], LongBin::List(Vec::new()));
            if let LongBin::Tree(tree) = bin {
                self.table[index] = LongBin::List(tree.untreeify());
            }
        }
        self.size -= 1;
        Some(removed)
    }

    /// Iterates the entries in `ConcurrentHashMap.entrySet()` order.
    pub fn iter(&self) -> impl Iterator<Item = (i64, &V)> {
        self.table.iter().flat_map(|bin| bin.entries())
    }

    /// Iterates the values in `ConcurrentHashMap.values()` order.
    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, v)| v)
    }
}

/// A `java.util.HashSet<String>` with Java's iteration order.
///
/// `java.util.HashSet` is a `HashMap` whose values are all one shared sentinel
/// (`HashSet.PRESENT`), so its iteration order is its backing map's and this
/// port is the same wrapper over [`JavaHashMap`].
///
/// `K` is how each `String` element is held, as for [`JavaHashMap`]: an owned
/// [`String`] by default, or a shared name such as
/// [`IndexFileName`](crate::index::IndexFileName), which a copy of the set
/// shares instead of copying, as Java's copies share the `String` objects.
#[derive(Clone)]
pub struct JavaHashSet<K = String> {
    map: JavaHashMap<(), K>,
}

/// `new HashSet<>()`, for any way of holding the elements.
impl<K> Default for JavaHashSet<K> {
    fn default() -> Self {
        JavaHashSet {
            map: JavaHashMap::default(),
        }
    }
}

impl JavaHashSet {
    /// `new HashSet<>()`.
    pub fn new() -> Self {
        Self::default()
    }

    /// `new HashSet<>(int initialCapacity)`.
    pub fn with_initial_capacity(initial_capacity: i32) -> Self {
        Self::sized(initial_capacity)
    }
}

impl<K> JavaHashSet<K> {
    /// [`with_initial_capacity`](JavaHashSet::with_initial_capacity), for any
    /// way of holding the elements.
    fn sized(initial_capacity: i32) -> Self {
        JavaHashSet {
            map: JavaHashMap::sized(initial_capacity),
        }
    }

    /// `HashSet.size()`.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// `HashSet.isEmpty()`.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// The current backing table length; see [`JavaHashMap::table_length`].
    pub fn table_length(&self) -> usize {
        self.map.table_length()
    }

    /// See [`JavaHashMap::is_treeified`].
    pub fn is_treeified(&self) -> bool {
        self.map.is_treeified()
    }
}

impl<K: Borrow<str>> JavaHashSet<K> {
    /// `HashSet.add(E)`, returning whether the set changed.
    pub fn insert(&mut self, value: K) -> bool {
        self.map.insert(value, ()).is_none()
    }

    /// `HashSet.remove(Object)`, returning whether the set changed.
    pub fn remove(&mut self, value: &str) -> bool {
        self.map.remove(value).is_some()
    }

    /// `HashSet.contains(Object)`.
    pub fn contains(&self, value: &str) -> bool {
        self.map.contains_key(value)
    }

    /// `HashSet.clear()`.
    pub fn clear(&mut self) {
        self.map.clear();
    }

    /// Iterates in `HashSet.iterator()` order.
    pub fn iter(&self) -> impl Iterator<Item = &K> {
        self.map.keys()
    }

    /// The elements as a [`std::collections::HashSet`], for the callers that
    /// only test membership and never write the set out.
    pub fn to_std(&self) -> std::collections::HashSet<String> {
        self.iter().map(|value| key_str(value).to_owned()).collect()
    }

    /// A copy of this set whose elements are `element` applied to each of its
    /// elements, in exactly this set's table and order (the copy
    /// `Object.clone` would make). `element` must keep each element's
    /// characters.
    pub(crate) fn map_elements<K2>(&self, element: impl FnMut(&K) -> K2) -> JavaHashSet<K2> {
        JavaHashSet {
            map: self.map.map_keys(element),
        }
    }
}

/// `new HashSet<>()` followed by one `add` per item, in the iterator's order.
///
/// This is the shape `SegmentInfo.setFiles` builds
/// (`SegmentInfo.java:309-320`). Java's collection constructor
/// `new HashSet<>(Collection)` pre-sizes its backing map instead and so reaches
/// a different table length; that shape is [`JavaHashSet::from_collection`].
impl<K: Borrow<str>> FromIterator<K> for JavaHashSet<K> {
    fn from_iter<I: IntoIterator<Item = K>>(iter: I) -> Self {
        let mut set = JavaHashSet::default();
        for value in iter {
            set.insert(value);
        }
        set
    }
}

impl<K: Borrow<str>> JavaHashSet<K> {
    /// `new HashSet<>(Collection)`.
    ///
    /// The backing map is pre-sized from the collection's size; the exact
    /// expression is checked against the running JVM by the differential test,
    /// because it has changed between JDK releases.
    pub fn from_collection<I>(values: I) -> Self
    where
        I: IntoIterator<Item = K>,
        I::IntoIter: ExactSizeIterator,
    {
        let values = values.into_iter();
        let mut set = Self::sized_for_collection(values.len());
        for value in values {
            set.insert(value);
        }
        set
    }

    /// `new HashSet<>(Collection)` over another set, which is borrowed: the
    /// same pre-sizing as [`from_collection`](Self::from_collection), and each
    /// element cloned in `source`'s iteration order. Cloning a shared element
    /// copies its reference, not its characters, as Java's copy does.
    pub fn from_set(source: &JavaHashSet<K>) -> Self
    where
        K: Clone,
    {
        let mut set = Self::sized_for_collection(source.len());
        // PERF: each element's stored hash is reused, as Java's `add` reads
        // the `String`'s cached `hashCode()`.
        for (hash, value) in source.map.hashed_keys() {
            set.map.insert_with_hash(hash, value.clone(), ());
        }
        set
    }

    /// `addAll(other)` for a set that is consumed: each element added in
    /// `other`'s iteration order, with its stored hash reused (Java's
    /// `String` caches its `hashCode()`).
    pub(crate) fn extend_from_set(&mut self, other: JavaHashSet<K>) {
        for (hash, value) in other.map.into_hashed_keys() {
            self.map.insert_with_hash(hash, value, ());
        }
    }

    /// The empty set `new HashSet<>(Collection)` starts from for a
    /// collection of `size` elements.
    fn sized_for_collection(size: usize) -> Self {
        // `HashMap.newHashMap(Math.max(c.size(), 12))`, i.e.
        // `new HashMap<>((int) Math.ceil(max(size, 12) / 0.75))`.
        let requested = (size as i32).max(12);
        let capacity = (requested as f64 / DEFAULT_LOAD_FACTOR as f64).ceil() as i32;
        JavaHashSet::sized(capacity)
    }
}

impl<K: Borrow<str>> Extend<K> for JavaHashSet<K> {
    fn extend<I: IntoIterator<Item = K>>(&mut self, iter: I) {
        for value in iter {
            self.insert(value);
        }
    }
}

impl<K> IntoIterator for JavaHashSet<K> {
    type Item = K;
    type IntoIter = std::vec::IntoIter<K>;

    fn into_iter(self) -> Self::IntoIter {
        let values: Vec<K> = self.map.into_keys().collect();
        values.into_iter()
    }
}

impl<'a, K: Borrow<str>> IntoIterator for &'a JavaHashSet<K> {
    type Item = &'a K;
    type IntoIter = Box<dyn Iterator<Item = &'a K> + 'a>;

    fn into_iter(self) -> Self::IntoIter {
        Box::new(self.iter())
    }
}

/// `AbstractSet.equals`, which compares contents and ignores iteration order.
impl<K: Borrow<str>> PartialEq for JavaHashSet<K> {
    fn eq(&self, other: &Self) -> bool {
        self.map == other.map
    }
}

impl<K: Borrow<str>> Eq for JavaHashSet<K> {}

impl<K: fmt::Debug + Borrow<str>> fmt::Debug for JavaHashSet<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

impl From<&JavaHashSet> for std::collections::HashSet<String> {
    fn from(set: &JavaHashSet) -> Self {
        set.to_std()
    }
}

// ---------------------------------------------------------------------------
// What `writeMapOfStrings` and `writeSetOfStrings` accept
// ---------------------------------------------------------------------------

/// A `Map<String, String>` whose iteration order is defined.
///
/// `DataOutput.writeMapOfStrings` takes a `Map<String, String>` and walks it
/// (`DataOutput.java:304-310`); this trait is that parameter, narrowed to the
/// maps whose order is something a reader could reproduce. A
/// [`std::collections::HashMap`] deliberately does not implement it.
pub trait JavaOrderedMap {
    /// `Map.size()`.
    fn entry_count(&self) -> usize;
    /// `Map.entrySet()`, in iteration order.
    fn entries(&self) -> Box<dyn Iterator<Item = (&String, &String)> + '_>;
}

/// A `Set<String>` whose iteration order is defined; the set counterpart of
/// [`JavaOrderedMap`], and the parameter of
/// `DataOutput.writeSetOfStrings` (`DataOutput.java:321-326`).
pub trait JavaOrderedSet {
    /// `Set.size()`.
    fn value_count(&self) -> usize;
    /// `Set.iterator()`, in iteration order.
    fn values(&self) -> Box<dyn Iterator<Item = &String> + '_>;
}

impl JavaOrderedMap for JavaHashMap<String> {
    fn entry_count(&self) -> usize {
        self.len()
    }
    fn entries(&self) -> Box<dyn Iterator<Item = (&String, &String)> + '_> {
        Box::new(self.iter())
    }
}

impl JavaOrderedSet for JavaHashSet {
    fn value_count(&self) -> usize {
        self.len()
    }
    fn values(&self) -> Box<dyn Iterator<Item = &String> + '_> {
        Box::new(self.iter())
    }
}

// ---------------------------------------------------------------------------
// The maps and sets DataInput hands back
// ---------------------------------------------------------------------------

/// `java.lang.String.compareTo(String)`.
///
/// Compares UTF-16 code units and falls back to the length difference, which is
/// the order a `java.util.TreeMap<String, ?>` iterates in. It is **not** the
/// order [`str`] compares in: Rust orders by UTF-8 bytes, i.e. by code point,
/// so it puts U+E000 before U+1D400 while Java, comparing the surrogate 0xD835
/// against 0xE000, puts U+1D400 first.
///
/// The two orders differ in that one case only, so the comparison runs on the
/// UTF-8 bytes and corrects it. Both strings are valid UTF-8, so their first
/// differing byte is either a continuation byte of two characters with the
/// same lead byte — same length, same range, where code-point order and UTF-16
/// order agree — or the lead byte of each differing character. Of the lead
/// bytes, only `F0..=F4` (a supplementary character, a surrogate pair in
/// UTF-16) against `EE`/`EF` (U+E000..U+FFFF, above the surrogates) orders the
/// other way in UTF-16. A string that is a byte prefix of the other is also a
/// UTF-16 prefix of it, so the shorter one sorts first in both.
pub fn java_compare_to(a: &str, b: &str) -> Ordering {
    // PERF: `String.compareTo` on Lucene's Latin-1 attribute keys is a byte
    // compare (`TreeMap.get` under `DataInput.readMapOfStrings`,
    // `DataInput.java:261-276`); transcoding both strings to UTF-16 per call
    // was 3 % of the instructions of every index open.
    let (left, right) = (a.as_bytes(), b.as_bytes());
    match left.iter().zip(right).position(|(x, y)| x != y) {
        None => left.len().cmp(&right.len()),
        Some(i) => {
            let (x, y) = (left[i], right[i]);
            if x >= 0xF0 && (0xEE..=0xEF).contains(&y) {
                Ordering::Less
            } else if y >= 0xF0 && (0xEE..=0xEF).contains(&x) {
                Ordering::Greater
            } else {
                x.cmp(&y)
            }
        }
    }
}

/// A `Map<String, String>` with the iteration order of whichever `java.util`
/// implementation Lucene is holding.
///
/// `DataInput.readMapOfStrings` does not hand back a `HashMap`: it returns
/// `Collections.emptyMap()` for a count of zero, `Collections.singletonMap` for
/// one, an unmodifiable `TreeMap` for two to ten and an unmodifiable `HashMap`
/// beyond that (`DataInput.java:261-276`). A `FieldInfo` read from a `.fnm`
/// therefore holds a **sorted** attribute map, and writing that `FieldInfo`
/// back out writes its attributes in sorted order — so a port that turned every
/// map into a `HashMap` on the way in would not rewrite the file it just read.
#[derive(Clone)]
pub enum JavaStringMap {
    /// `Collections.emptyMap()`, `Collections.singletonMap` or a `TreeMap`:
    /// all three iterate in ascending [`java_compare_to`] key order.
    Sorted(Vec<(String, String)>),
    /// A `java.util.HashMap`, in bucket order.
    Hash(JavaHashMap<String>),
}

impl Default for JavaStringMap {
    fn default() -> Self {
        JavaStringMap::Sorted(Vec::new())
    }
}

impl JavaStringMap {
    /// The map `DataInput.readMapOfStrings` builds for `entries` read in file
    /// order (`DataInput.java:261-276`).
    pub fn from_read(entries: Vec<(String, String)>) -> Self {
        if entries.len() > 10 {
            // `new HashMap<>()` then one `put` per entry, in file order.
            JavaStringMap::Hash(entries.into_iter().collect())
        } else {
            // Empty, singleton and `TreeMap` alike iterate sorted.
            let mut sorted = entries;
            sorted.sort_by(|(a, _), (b, _)| java_compare_to(a, b));
            // A repeated key is a later `put` over an earlier one, so the last
            // value read wins, as it does in the `TreeMap` Java fills.
            sorted.dedup_by(|(later_key, later_value), (kept_key, kept_value)| {
                if later_key == kept_key {
                    *kept_value = std::mem::take(later_value);
                    true
                } else {
                    false
                }
            });
            JavaStringMap::Sorted(sorted)
        }
    }

    /// Iterates in the underlying implementation's order.
    pub fn iter(&self) -> Box<dyn Iterator<Item = (&String, &String)> + '_> {
        match self {
            JavaStringMap::Sorted(entries) => Box::new(entries.iter().map(|(k, v)| (k, v))),
            JavaStringMap::Hash(map) => Box::new(map.iter()),
        }
    }

    /// `Map.get(Object)`.
    pub fn get(&self, key: &str) -> Option<&String> {
        match self {
            JavaStringMap::Sorted(entries) => entries
                .binary_search_by(|(k, _)| java_compare_to(k, key))
                .ok()
                .map(|index| &entries[index].1),
            JavaStringMap::Hash(map) => map.get(key),
        }
    }

    /// Where `key`'s entry sits, for [`value_at`](Self::value_at): `Map.get`
    /// split in two, so that the holder of a shared map that is never mutated
    /// can keep the answer without keeping a borrow of the map.
    pub(crate) fn slot_of(&self, key: &str) -> Option<(usize, usize)> {
        match self {
            JavaStringMap::Sorted(entries) => entries
                .binary_search_by(|(k, _)| java_compare_to(k, key))
                .ok()
                .map(|index| (index, 0)),
            JavaStringMap::Hash(map) => map.slot_of(key),
        }
    }

    /// The value at a slot [`slot_of`](Self::slot_of) answered on this same,
    /// unmodified map.
    pub(crate) fn value_at(&self, slot: (usize, usize)) -> &String {
        match self {
            JavaStringMap::Sorted(entries) => &entries[slot.0].1,
            JavaStringMap::Hash(map) => map.value_at(slot),
        }
    }

    /// `Map.size()`.
    pub fn len(&self) -> usize {
        match self {
            JavaStringMap::Sorted(entries) => entries.len(),
            JavaStringMap::Hash(map) => map.len(),
        }
    }

    /// `Map.isEmpty()`.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The entries as a [`std::collections::HashMap`], for the callers that
    /// only look things up and never write the map out.
    pub fn to_std(&self) -> HashMap<String, String> {
        self.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    /// [`to_std`](Self::to_std) for a map that is no longer needed: the
    /// entries are moved, not copied.
    pub fn into_std(self) -> HashMap<String, String> {
        // PERF: the keys and values move into the new map, as Java's
        // `Map.copyOf` shares the `String`s it copies (`SegmentInfo.java:137,142`);
        // the table is sized once.
        let mut map = HashMap::with_capacity(self.len());
        match self {
            JavaStringMap::Sorted(entries) => map.extend(entries),
            JavaStringMap::Hash(hash) => map.extend(hash.into_entries()),
        }
        map
    }

    /// `new HashMap<>(this)`, which is what `putAttribute` does before it puts.
    pub fn to_java_hash_map(&self) -> JavaHashMap<String> {
        JavaHashMap::copy_of_entries(self.iter().map(|(k, v)| (k.clone(), v.clone())))
    }
}

impl JavaStringMap {
    /// `Map.copyOf(Map)`, as `SegmentInfo`'s constructor, `setDiagnostics` and
    /// `addDiagnostics` all use (`SegmentInfo.java:87`, `:137`, `:142`).
    ///
    /// **Divergence from Lucene 10.6.1, and an unavoidable one.**
    /// `Map.copyOf` returns a `java.util.ImmutableCollections.MapN`, whose
    /// iteration order is decided by a `SALT32L` drawn once per JVM at class
    /// initialisation. Two runs of *Lucene itself* therefore write the `.si`
    /// diagnostics of one identical segment in different byte orders — measured
    /// by `seal_bytes::lucenes_own_si_diagnostics_order_is_not_stable_between_jvms`
    /// — so there is no order here for a port to reproduce. This one sorts, the
    /// order a `TreeMap` would give and the order
    /// `DataInput.readMapOfStrings` gives the map back for two to ten entries,
    /// which makes Rucene's own output byte-stable. Nothing in the format
    /// depends on the order, so no reader can tell.
    pub fn immutable_copy_of<I>(entries: I) -> Self
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let entries: Vec<(String, String)> = entries.into_iter().collect();
        let mut sorted = entries;
        sorted.sort_by(|(a, _), (b, _)| java_compare_to(a, b));
        sorted.dedup_by(|(later_key, later_value), (kept_key, kept_value)| {
            if later_key == kept_key {
                *kept_value = std::mem::take(later_value);
                true
            } else {
                false
            }
        });
        JavaStringMap::Sorted(sorted)
    }
}

impl JavaOrderedMap for JavaStringMap {
    fn entry_count(&self) -> usize {
        self.len()
    }
    fn entries(&self) -> Box<dyn Iterator<Item = (&String, &String)> + '_> {
        self.iter()
    }
}

impl fmt::Display for JavaStringMap {
    /// Renders the map the way `java.util.AbstractMap.toString()` does:
    /// `{key=value, key=value}`, in the map's own iteration order, and `{}`
    /// when it is empty.
    ///
    /// Every `java.util.Map` Lucene holds inherits that body — `HashMap`,
    /// `TreeMap` and the `Collections.unmodifiableMap` wrapper alike — so a
    /// `toString()` that appends a map, as `SegmentInfo.toStringVerbose()`
    /// appends its diagnostics and its attributes, prints exactly this.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("{")?;
        for (i, (key, value)) in self.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{key}={value}")?;
        }
        f.write_str("}")
    }
}

impl From<JavaHashMap<String>> for JavaStringMap {
    fn from(map: JavaHashMap<String>) -> Self {
        JavaStringMap::Hash(map)
    }
}

/// `new HashMap<>()` then one `put` per item, wrapped as [`JavaStringMap::Hash`].
impl FromIterator<(String, String)> for JavaStringMap {
    fn from_iter<I: IntoIterator<Item = (String, String)>>(iter: I) -> Self {
        JavaStringMap::Hash(iter.into_iter().collect())
    }
}

/// `AbstractMap.equals`, which compares contents and ignores iteration order.
impl PartialEq for JavaStringMap {
    fn eq(&self, other: &Self) -> bool {
        // PERF: walks each variant directly; the boxed `iter()` cost one
        // allocation per comparison, and `Lucene94FieldInfosFormat.read`
        // compares every field's attributes with the previous field's.
        let contains =
            |(k, v): (&String, &String)| other.get(k).is_some_and(|other_v| other_v == v);
        self.len() == other.len()
            && match self {
                JavaStringMap::Sorted(entries) => entries.iter().all(|(k, v)| contains((k, v))),
                JavaStringMap::Hash(map) => map.iter().all(contains),
            }
    }
}

impl Eq for JavaStringMap {}

impl fmt::Debug for JavaStringMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

/// A `Set<String>` with the iteration order of whichever `java.util`
/// implementation Lucene is holding; the set counterpart of [`JavaStringMap`].
///
/// `DataInput.readSetOfStrings` dispatches the same way: empty, singleton,
/// `TreeSet` for two to ten, `HashSet` beyond (`DataInput.java:283-296`).
#[derive(Clone)]
pub enum JavaStringSet {
    /// Empty, singleton or `TreeSet`: all iterate in ascending
    /// [`java_compare_to`] order.
    Sorted(Vec<String>),
    /// A `java.util.HashSet`, in bucket order.
    Hash(JavaHashSet),
}

impl Default for JavaStringSet {
    fn default() -> Self {
        JavaStringSet::Sorted(Vec::new())
    }
}

impl JavaStringSet {
    /// The set `DataInput.readSetOfStrings` builds for `values` read in file
    /// order (`DataInput.java:283-296`).
    pub fn from_read(values: Vec<String>) -> Self {
        if values.len() > 10 {
            JavaStringSet::Hash(values.into_iter().collect())
        } else {
            let mut sorted = values;
            sorted.sort_by(|a, b| java_compare_to(a, b));
            sorted.dedup();
            JavaStringSet::Sorted(sorted)
        }
    }

    /// Iterates in the underlying implementation's order.
    pub fn iter(&self) -> Box<dyn Iterator<Item = &String> + '_> {
        match self {
            JavaStringSet::Sorted(values) => Box::new(values.iter()),
            JavaStringSet::Hash(set) => Box::new(set.iter()),
        }
    }

    /// `Set.contains(Object)`.
    pub fn contains(&self, value: &str) -> bool {
        match self {
            JavaStringSet::Sorted(values) => values
                .binary_search_by(|v| java_compare_to(v, value))
                .is_ok(),
            JavaStringSet::Hash(set) => set.contains(value),
        }
    }

    /// `Set.size()`.
    pub fn len(&self) -> usize {
        match self {
            JavaStringSet::Sorted(values) => values.len(),
            JavaStringSet::Hash(set) => set.len(),
        }
    }

    /// `Set.isEmpty()`.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The elements as a [`std::collections::HashSet`].
    pub fn to_std(&self) -> std::collections::HashSet<String> {
        self.iter().cloned().collect()
    }
}

impl JavaOrderedSet for JavaStringSet {
    fn value_count(&self) -> usize {
        self.len()
    }
    fn values(&self) -> Box<dyn Iterator<Item = &String> + '_> {
        self.iter()
    }
}

impl From<JavaHashSet> for JavaStringSet {
    fn from(set: JavaHashSet) -> Self {
        JavaStringSet::Hash(set)
    }
}

impl FromIterator<String> for JavaStringSet {
    fn from_iter<I: IntoIterator<Item = String>>(iter: I) -> Self {
        JavaStringSet::Hash(iter.into_iter().collect())
    }
}

impl IntoIterator for JavaStringSet {
    type Item = String;
    type IntoIter = std::vec::IntoIter<String>;

    fn into_iter(self) -> Self::IntoIter {
        match self {
            JavaStringSet::Sorted(values) => values.into_iter(),
            JavaStringSet::Hash(set) => set.into_iter().collect::<Vec<_>>().into_iter(),
        }
    }
}

impl<'a> IntoIterator for &'a JavaStringSet {
    type Item = &'a String;
    type IntoIter = Box<dyn Iterator<Item = &'a String> + 'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl PartialEq for JavaStringSet {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().all(|v| other.contains(v))
    }
}

impl Eq for JavaStringSet {}

impl fmt::Debug for JavaStringSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

/// The unmodifiable set `Set.of(...)` and `Set.copyOf(...)` return
/// (`java.util.ImmutableCollections.SetN`), which
/// `FieldInfos.FieldNumbers.getFieldNames()` hands out (`FieldInfos.java:690-692`)
/// and `IndexWriter.getFieldNames()` passes on (`IndexWriter.java:2147-2150`).
///
/// It answers every query of a `Set`; its mutators throw
/// `UnsupportedOperationException` without a message
/// (`ImmutableCollections.uoe()`), whatever the argument. It is a copy: later
/// changes to the collection it was copied from do not reach it. Its
/// iteration order, which the JDK draws from a per-JVM random salt, is
/// unspecified, as in Java.
#[derive(Clone, PartialEq, Eq)]
pub struct ImmutableSet<T: Eq + std::hash::Hash> {
    elements: std::collections::HashSet<T>,
}

impl<T: Eq + std::hash::Hash> ImmutableSet<T> {
    /// `Set.copyOf(coll)` / `Set.of(e...)`: an unmodifiable set of the
    /// distinct `elements`.
    pub fn copy_of(elements: impl IntoIterator<Item = T>) -> Self {
        Self {
            elements: elements.into_iter().collect(),
        }
    }

    /// `size()`.
    pub fn len(&self) -> usize {
        self.elements.len()
    }

    /// `isEmpty()`.
    pub fn is_empty(&self) -> bool {
        self.elements.is_empty()
    }

    /// `contains(o)`.
    pub fn contains<Q>(&self, value: &Q) -> bool
    where
        T: std::borrow::Borrow<Q>,
        Q: Eq + std::hash::Hash + ?Sized,
    {
        self.elements.contains(value)
    }

    /// `iterator()`.
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.elements.iter()
    }

    /// `add(e)`.
    ///
    /// # Errors
    ///
    /// Always `UnsupportedOperationException`.
    pub fn add(&self, _value: T) -> crate::error::Result<bool> {
        Err(Self::uoe())
    }

    /// `remove(o)`.
    ///
    /// # Errors
    ///
    /// Always `UnsupportedOperationException`.
    pub fn remove<Q: ?Sized>(&self, _value: &Q) -> crate::error::Result<bool> {
        Err(Self::uoe())
    }

    /// `clear()`.
    ///
    /// # Errors
    ///
    /// Always `UnsupportedOperationException`.
    pub fn clear(&self) -> crate::error::Result<()> {
        Err(Self::uoe())
    }

    /// `ImmutableCollections.uoe()`: `new UnsupportedOperationException()`.
    fn uoe() -> crate::error::LuceneError {
        crate::error::LuceneError::from(crate::error::LuceneErrorKind::Unchecked {
            class: "java.lang.UnsupportedOperationException",
            message: None,
            cause: None,
        })
    }
}

impl<T: Eq + std::hash::Hash + fmt::Debug> fmt::Debug for ImmutableSet<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.elements.iter()).finish()
    }
}

impl<'a, T: Eq + std::hash::Hash> IntoIterator for &'a ImmutableSet<T> {
    type Item = &'a T;
    type IntoIter = std::collections::hash_set::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.elements.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `ConcurrentHashMap<Long, Integer>.values()` after `size` puts of
    /// `first + step * i -> i`, recorded from the JDK (21 and 25 give the same
    /// orders). The sizes stand around the resizes, at 12, 24 and 48 entries;
    /// a step of 8 splits bins of several nodes, and a step of 64 presizes the
    /// table at 9 entries and treeifies its two bins.
    #[test]
    fn concurrent_long_hash_map_iterates_in_the_order_of_the_jdk() {
        #[rustfmt::skip]
        let recorded: &[(i64, i64, usize, &str)] = &[
            (10, 1, 11, "6 7 8 9 10 0 1 2 3 4 5"),
            (10, 1, 12, "0 1 2 3 4 5 6 7 8 9 10 11"),
            (10, 1, 13, "0 1 2 3 4 5 6 7 8 9 10 11 12"),
            (10, 1, 24, "0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23"),
            (10, 1, 25, "0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24"),
            (10, 1, 48, "0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 \
                25 26 27 28 29 30 31 32 33 34 35 36 37 38 39 40 41 42 43 44 45 46 \
                47"),
            (0, 8, 11, "0 2 4 6 8 10 1 3 5 7 9"),
            (0, 8, 12, "8 4 0 9 5 1 6 2 10 7 3 11"),
            (0, 8, 13, "8 4 0 12 9 5 1 6 2 10 7 3 11"),
            (0, 8, 24, "16 0 8 17 1 9 18 10 2 19 11 3 12 4 20 13 5 21 14 6 22 15 7 23"),
            (0, 8, 25, "16 0 8 24 17 1 9 18 10 2 19 11 3 12 4 20 13 5 21 14 6 22 15 7 23"),
            (0, 8, 48, "32 0 16 33 1 17 34 2 18 35 3 19 36 20 4 37 21 5 38 22 6 39 23 7 24 \
                8 40 25 9 41 26 10 42 27 11 43 28 12 44 29 13 45 30 14 46 31 15 47"),
            (0, 64, 11, "6 4 2 0 8 10 7 5 3 1 9"),
            (0, 64, 12, "6 4 2 0 8 10 7 5 3 1 9 11"),
            (0, 64, 13, "6 4 2 0 8 10 12 7 5 3 1 9 11"),
            (0, 64, 24, "22 20 18 6 4 2 0 8 10 12 14 16 23 21 19 7 5 3 1 9 11 13 15 17"),
            (0, 64, 25, "24 22 20 18 6 4 2 0 8 10 12 14 16 23 21 19 7 5 3 1 9 11 13 15 17"),
            (0, 64, 48, "46 44 42 40 38 36 34 32 30 28 26 24 22 20 18 6 4 2 0 8 10 12 14 16 \
                47 45 43 41 39 37 35 33 31 29 27 25 23 21 19 7 5 3 1 9 11 13 15 17"),
        ];
        for &(first, step, size, order) in recorded {
            let mut map = JavaConcurrentLongHashMap::new();
            for i in 0..size {
                assert_eq!(map.insert(first + step * i as i64, i), None);
            }
            assert_eq!(map.len(), size);
            let values: Vec<String> = map.values().map(ToString::to_string).collect();
            assert_eq!(
                values.join(" "),
                order,
                "keys from {first} by {step}, {size} entries"
            );
        }
    }

    /// `from_set` is `new HashSet<>(Collection)` over a borrowed set: the
    /// table length and the iteration order `from_collection` reaches from a
    /// copy of the same set, which it leaves unchanged.
    #[test]
    fn java_hash_set_from_set_matches_from_collection_of_a_copy() {
        for count in [0usize, 1, 11, 12, 13, 40, 300] {
            // Built by one `add` per name, as `SegmentInfo.setFiles` does.
            let source: JavaHashSet = (0..count).map(|i| format!("_{i}.si")).collect();
            let copied = JavaHashSet::from_set(&source);
            let collected = JavaHashSet::from_collection(source.clone());
            assert_eq!(copied.table_length(), collected.table_length(), "{count}");
            assert_eq!(
                copied.iter().collect::<Vec<_>>(),
                collected.iter().collect::<Vec<_>>(),
                "{count}"
            );
            assert_eq!(source.len(), count);
        }
    }

    /// A set holding its names shared ([`IndexFileName`]) has the table and the
    /// order of the same `add`s on a `String` set; so do its `from_set` copy,
    /// which shares every name instead of copying it (positive control: the
    /// `map_elements` copy to `String`s holds other allocations), and that
    /// copy.
    ///
    /// [`IndexFileName`]: crate::index::IndexFileName
    #[test]
    fn java_hash_set_of_shared_names_orders_like_strings_and_copies_references() {
        use crate::index::IndexFileName;
        fn order<K: Borrow<str>>(set: &JavaHashSet<K>) -> Vec<&str> {
            set.iter().map(key_str).collect()
        }
        fn same_allocation(set: &JavaHashSet<IndexFileName>, name: &str) -> bool {
            set.iter()
                .any(|held| std::ptr::eq(held.as_str(), name) && held.as_str() == name)
        }
        for count in [0usize, 1, 11, 12, 13, 40, 300] {
            let names: Vec<String> = (0..count).map(|i| format!("_{i}.si")).collect();
            let strings: JavaHashSet = names.iter().cloned().collect();
            let shared: JavaHashSet<IndexFileName> = names
                .iter()
                .map(|name| IndexFileName::shared(name))
                .collect();
            assert_eq!(shared.table_length(), strings.table_length(), "{count}");
            assert_eq!(order(&shared), order(&strings), "{count}");

            let copy = JavaHashSet::from_set(&shared);
            let string_copy = JavaHashSet::from_set(&strings);
            assert_eq!(copy.table_length(), string_copy.table_length(), "{count}");
            assert_eq!(order(&copy), order(&string_copy), "{count}");
            assert!(copy
                .iter()
                .all(|name| same_allocation(&shared, name.as_str())));

            let mapped = shared.map_elements(|name| name.as_str().to_owned());
            assert_eq!(mapped.table_length(), shared.table_length(), "{count}");
            assert_eq!(order(&mapped), order(&shared), "{count}");
            assert!(mapped.iter().all(|name| !same_allocation(&shared, name)));
            assert!(mapped == strings);
        }
    }

    /// `into_std` moves exactly the entries `to_std` copies, for both shapes
    /// `readMapOfStrings` builds: sorted (up to ten entries) and hashed.
    #[test]
    fn java_string_map_into_std_moves_the_entries_to_std_copies() {
        for count in [0usize, 1, 10, 11, 40] {
            let entries: Vec<(String, String)> = (0..count)
                .map(|i| (format!("key{i}"), format!("value{i}")))
                .collect();
            let map = JavaStringMap::from_read(entries);
            assert_eq!(
                matches!(map, JavaStringMap::Hash(_)),
                count > 10,
                "count {count}"
            );
            let copied = map.to_std();
            let moved = map.into_std();
            assert_eq!(moved, copied, "count {count}");
            assert_eq!(moved.len(), count);
        }
    }

    #[test]
    fn table_size_for_matches_javas_edge_cases() {
        // `-1 >>> numberOfLeadingZeros(cap - 1)` with the shift masked to five
        // bits: 0 and 1 both leave the intermediate at -1.
        assert_eq!(table_size_for(0), 1);
        assert_eq!(table_size_for(1), 1);
        assert_eq!(table_size_for(2), 2);
        assert_eq!(table_size_for(3), 4);
        assert_eq!(table_size_for(4), 4);
        assert_eq!(table_size_for(5), 8);
        assert_eq!(table_size_for(1 << 29), 1 << 29);
        assert_eq!(table_size_for((1 << 29) + 1), 1 << 30);
        assert_eq!(table_size_for(i32::MAX), MAXIMUM_CAPACITY as i32);
    }

    #[test]
    fn string_hash_code_uses_utf16_code_units() {
        assert_eq!(java_string_hash_code(""), 0);
        assert_eq!(java_string_hash_code("a"), 97);
        // "Aa" and "BB" are the canonical `String.hashCode` collision.
        assert_eq!(java_string_hash_code("Aa"), java_string_hash_code("BB"));
        // U+1D400 is a surrogate pair: 0xD835, 0xDC00.
        assert_eq!(
            java_string_hash_code("\u{1D400}"),
            0xD835i32.wrapping_mul(31).wrapping_add(0xDC00)
        );
    }

    #[test]
    fn default_constructor_allocates_sixteen_on_first_put() {
        let mut map: JavaHashMap<String> = JavaHashMap::new();
        assert_eq!(map.table_length(), 0);
        map.insert("k".to_string(), "v".to_string());
        assert_eq!(map.table_length(), DEFAULT_INITIAL_CAPACITY);
    }

    #[test]
    fn copy_of_presizes_and_so_changes_the_table_length() {
        let two: JavaHashMap<String> = [
            ("PerFieldPostingsFormat.format", "Lucene104"),
            ("PerFieldPostingsFormat.suffix", "0"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        assert_eq!(two.table_length(), 16);
        // `new HashMap<>(m)` with two entries pre-sizes to
        // `tableSizeFor((int)(2 / 0.75f + 1.0f))` == `tableSizeFor(3)` == 4.
        let copy = JavaHashMap::copy_of(&two);
        assert_eq!(copy.table_length(), 4);
        assert_eq!(copy, two);
    }

    #[test]
    fn resize_preserves_the_chain_order_within_a_bucket() {
        // "Aa" and "BB" have the same `String.hashCode`, so they share a bucket
        // at every table length; the one inserted first stays first.
        let mut map: JavaHashMap<i32> = JavaHashMap::new();
        map.insert("Aa".to_string(), 1);
        map.insert("BB".to_string(), 2);
        let before: Vec<&String> = map.keys().collect();
        assert_eq!(before, vec!["Aa", "BB"]);
        for i in 0..40 {
            map.insert(format!("filler{i}"), i);
        }
        assert!(map.table_length() > DEFAULT_INITIAL_CAPACITY);
        let after: Vec<String> = map
            .keys()
            .filter(|k| k.as_str() == "Aa" || k.as_str() == "BB")
            .cloned()
            .collect();
        assert_eq!(after, vec!["Aa".to_string(), "BB".to_string()]);
    }

    #[test]
    fn removing_and_reinserting_moves_the_key_to_the_tail_of_its_bucket() {
        let mut map: JavaHashMap<i32> = JavaHashMap::new();
        map.insert("Aa".to_string(), 1);
        map.insert("BB".to_string(), 2);
        assert_eq!(map.remove("Aa"), Some(1));
        map.insert("Aa".to_string(), 3);
        let keys: Vec<&String> = map.keys().collect();
        assert_eq!(keys, vec!["BB", "Aa"]);
    }

    #[test]
    fn set_is_its_backing_map() {
        let set: JavaHashSet = ["_9.fdt", "_9.fdx", "_9.nvd"]
            .into_iter()
            .map(str::to_string)
            .collect();
        assert_eq!(set.len(), 3);
        assert_eq!(set.table_length(), DEFAULT_INITIAL_CAPACITY);
        assert!(set.contains("_9.fdx"));
        assert!(!set.contains("_9.tim"));
    }

    /// `String.compareTo` by definition: UTF-16 code units, then the length
    /// difference. The oracle [`java_compare_to`] must agree with.
    fn utf16_compare_to(a: &str, b: &str) -> Ordering {
        a.encode_utf16().cmp(b.encode_utf16())
    }

    #[test]
    fn java_compare_to_orders_by_utf16_code_units() {
        let cases = [
            (
                "PerFieldPostingsFormat.format",
                "PerFieldPostingsFormat.suffix",
            ),
            ("", ""),
            ("", "a"),
            ("abc", "abd"),
            ("ab", "abc"),
            ("é", "f"),
            // A supplementary character (surrogate pair 0xD835 0xDC00) sorts
            // before U+E000..U+FFFF in UTF-16 but after them by code point.
            ("\u{1D400}", "\u{E000}"),
            ("\u{10000}", "\u{FFFF}"),
            ("x\u{10FFFF}", "x\u{EFFF}"),
            ("\u{D7FF}", "\u{10000}"),
            ("\u{1D400}a", "\u{1D400}b"),
            ("\u{10000}", "\u{10001}"),
        ];
        for (a, b) in cases {
            assert_eq!(
                java_compare_to(a, b),
                utf16_compare_to(a, b),
                "{a:?} vs {b:?}"
            );
            assert_eq!(
                java_compare_to(b, a),
                utf16_compare_to(b, a),
                "{b:?} vs {a:?}"
            );
        }
    }

    /// Characters from every UTF-8 length and both sides of the surrogate
    /// range, so that random pairs keep hitting the case UTF-8 and UTF-16
    /// order differently.
    fn mixed_char() -> impl proptest::strategy::Strategy<Value = char> {
        use proptest::prelude::*;
        prop_oneof![
            Just('a'),
            Just('z'),
            Just('é'),
            Just('\u{D7FF}'),
            Just('\u{E000}'),
            Just('\u{FFFF}'),
            Just('\u{10000}'),
            Just('\u{1D400}'),
            Just('\u{10FFFF}'),
            any::<char>(),
        ]
    }

    proptest::proptest! {
        #[test]
        fn java_compare_to_matches_utf16_order(
            prefix in proptest::collection::vec(mixed_char(), 0..4),
            a in proptest::collection::vec(mixed_char(), 0..4),
            b in proptest::collection::vec(mixed_char(), 0..4),
        ) {
            let a: String = prefix.iter().chain(&a).collect();
            let b: String = prefix.iter().chain(&b).collect();
            proptest::prop_assert_eq!(java_compare_to(&a, &b), utf16_compare_to(&a, &b));
        }
    }
}

// ---------------------------------------------------------------------------
// java.lang.Object.hashCode() and the java.util hash helpers
// ---------------------------------------------------------------------------

/// A value with a Java `hashCode()`: the `int` the Java object it stands for
/// returns, reproduced exactly so that a `java.util.HashMap` keyed by it
/// iterates in Java's order.
///
/// Equality is the type's [`Eq`], which stands for Java's `equals(Object)`
/// and must be consistent with [`java_hash_code`](Self::java_hash_code).
pub trait JavaHashCode {
    /// `Object.hashCode()` of the Java object this value stands for.
    fn java_hash_code(&self) -> i32;
}

/// `Boolean.hashCode(boolean)`: `1231` for `true`, `1237` for `false`.
pub fn java_boolean_hash_code(value: bool) -> i32 {
    if value {
        1231
    } else {
        1237
    }
}

/// `Float.hashCode(float)`: `Float.floatToIntBits`, which collapses every NaN
/// to the canonical `0x7fc00000`.
pub fn java_float_hash_code(value: f32) -> i32 {
    if value.is_nan() {
        0x7fc0_0000
    } else {
        value.to_bits() as i32
    }
}

/// `Double.hashCode(double)`: `(int) (bits ^ (bits >>> 32))` over
/// `Double.doubleToLongBits`, which collapses every NaN to
/// `0x7ff8000000000000`.
pub fn java_double_hash_code(value: f64) -> i32 {
    let bits = if value.is_nan() {
        0x7ff8_0000_0000_0000u64
    } else {
        value.to_bits()
    };
    (bits ^ (bits >> 32)) as i32
}

/// `Long.hashCode(long)`: `(int) (value ^ (value >>> 32))`.
pub fn java_long_hash_code(value: i64) -> i32 {
    (value ^ ((value as u64) >> 32) as i64) as i32
}

/// `Arrays.hashCode(int[])` over a non-`null` array: `31 * h + e` from `1`.
/// `Objects.hash(Object...)` is the same fold over its arguments' hash codes.
pub fn java_arrays_hash_code_ints(values: &[i32]) -> i32 {
    values
        .iter()
        .fold(1i32, |h, &e| h.wrapping_mul(31).wrapping_add(e))
}

/// `Arrays.hashCode(byte[])` over a non-`null` array: `31 * h + e` from `1`,
/// each byte sign-extended as Java's `byte` is.
pub fn java_arrays_hash_code_bytes(values: &[u8]) -> i32 {
    values.iter().fold(1i32, |h, &e| {
        h.wrapping_mul(31).wrapping_add(i32::from(e as i8))
    })
}

/// `Arrays.hashCode(float[])` over a non-`null` array.
pub fn java_arrays_hash_code_floats(values: &[f32]) -> i32 {
    values.iter().fold(1i32, |h, &e| {
        h.wrapping_mul(31).wrapping_add(java_float_hash_code(e))
    })
}

/// `Arrays.equals(float[], float[])` over non-`null` arrays: the same length
/// and every pair of elements equal as `Float.equals` compares them, that is,
/// by `Float.floatToIntBits`. Unlike `==`, it holds for two `NaN`s, whatever
/// their payloads, and fails for `0.0` against `-0.0`.
pub fn java_arrays_equals_floats(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(&a, &b)| java_float_hash_code(a) == java_float_hash_code(b))
}

/// `Arrays.equals(double[], double[])` over non-`null` arrays, by
/// `Double.doubleToLongBits`; see [`java_arrays_equals_floats`].
pub fn java_arrays_equals_doubles(a: &[f64], b: &[f64]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(&a, &b)| (a.is_nan() && b.is_nan()) || a.to_bits() == b.to_bits())
}

/// `Arrays.hashCode(double[])` over a non-`null` array.
pub fn java_arrays_hash_code_doubles(values: &[f64]) -> i32 {
    values.iter().fold(1i32, |h, &e| {
        h.wrapping_mul(31).wrapping_add(java_double_hash_code(e))
    })
}

/// `Arrays.hashCode(long[])` over a non-`null` array.
pub fn java_arrays_hash_code_longs(values: &[i64]) -> i32 {
    values.iter().fold(1i32, |h, &e| {
        h.wrapping_mul(31).wrapping_add(java_long_hash_code(e))
    })
}

/// The stand-in this port uses for a Java hash code that is an *identity*
/// hash: `Object.hashCode()` of an enum constant, of a `Class`, of a
/// singleton or of any object that does not override `hashCode()`.
///
/// **Divergence from Lucene 10.6.1.** The JVM draws an identity hash at
/// random the first time it is asked for one, so the value differs from one
/// JVM run to the next and no port can reproduce it. Everything that depends
/// on it — `Enum.hashCode()`, `getClass().hashCode()`, the hash code of a
/// stateless singleton — is therefore unreproducible in Java itself. This port
/// substitutes `String.hashCode()` of a stable name of the object (its Java
/// binary class name, or `Class$CONSTANT` for an enum constant), which keeps
/// the two properties a hash code must have — stable for one object, and
/// consistent with `equals` — and is the same in every run.
pub fn java_identity_hash_code_stand_in(stable_name: &str) -> i32 {
    java_string_hash_code(stable_name)
}

impl JavaHashCode for String {
    /// `String.hashCode()`.
    fn java_hash_code(&self) -> i32 {
        java_string_hash_code(self)
    }
}

impl JavaHashCode for i32 {
    /// `Integer.hashCode(int)`: the value itself.
    fn java_hash_code(&self) -> i32 {
        *self
    }
}

impl JavaHashCode for i64 {
    /// `Long.hashCode(long)`.
    fn java_hash_code(&self) -> i32 {
        java_long_hash_code(*self)
    }
}

/// `HashMap.hash(Object)` over an already computed `hashCode()`:
/// `h ^ (h >>> 16)`.
pub fn spread_hash(h: i32) -> i32 {
    h ^ ((h as u32) >> 16) as i32
}

/// One `HashMap.Node` of a [`JavaObjectHashMap`].
#[derive(Clone, Debug)]
struct ObjectEntry<K, V> {
    hash: i32,
    key: K,
    value: V,
}

/// A `java.util.HashMap<K, V>` with Java's iteration order, for any key with a
/// Java [`hashCode()`](JavaHashCode).
///
/// Equivalent to `java.util.HashMap` for the operations Lucene performs on
/// maps keyed by its own value objects — `Query`, `Term` — whose iteration
/// order reaches a result: the bucket index `(h ^ (h >>> 16)) & (n - 1)`,
/// insertion-ordered chains appended at the tail, the lazily allocated
/// 16-slot table, the doubling resize at a load factor of 0.75 that keeps each
/// chain's order, and the extra resize `treeifyBin` performs while the table
/// is shorter than [`MIN_TREEIFY_CAPACITY`].
///
/// **Divergence from Lucene 10.6.1.** A bucket that reaches
/// `TREEIFY_THRESHOLD + 1` keys once the table is [`MIN_TREEIFY_CAPACITY`]
/// long becomes a red-black tree in Java, ordered by `compareTo` when the keys
/// are `Comparable` and otherwise by `System.identityHashCode` — an identity
/// hash no port can reproduce. This map keeps the chain, as
/// [`JavaHashMap`] does (see the module docs);
/// [`is_treeified`](Self::is_treeified) reports when that shape is reached.
#[derive(Clone)]
pub struct JavaObjectHashMap<K, V> {
    table: Vec<Vec<ObjectEntry<K, V>>>,
    size: usize,
    threshold: i32,
    treeified: bool,
}

impl<K, V> Default for JavaObjectHashMap<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: fmt::Debug, V: fmt::Debug> fmt::Debug for JavaObjectHashMap<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl<K, V> JavaObjectHashMap<K, V> {
    /// `new HashMap<>()`.
    pub fn new() -> Self {
        Self {
            table: Vec::new(),
            size: 0,
            threshold: 0,
            treeified: false,
        }
    }

    /// `new HashMap<>(int initialCapacity)`.
    pub fn with_initial_capacity(initial_capacity: i32) -> Self {
        // `HashMap(int, float)`: `IllegalArgumentException("Illegal initial
        // capacity: " + initialCapacity)`.
        if initial_capacity < 0 {
            crate::store::java_nio_file::throw_unchecked(
                "java.lang.IllegalArgumentException",
                Some(&format!("Illegal initial capacity: {initial_capacity}")),
            );
        }
        Self {
            table: Vec::new(),
            size: 0,
            threshold: table_size_for(initial_capacity),
            treeified: false,
        }
    }

    /// `HashMap.size()`.
    pub fn len(&self) -> usize {
        self.size
    }

    /// `HashMap.isEmpty()`.
    pub fn is_empty(&self) -> bool {
        self.size == 0
    }

    /// Whether a bucket reached the shape Java would have turned into a tree.
    pub fn is_treeified(&self) -> bool {
        self.treeified
    }

    /// `HashMap.clear()`, which keeps the table.
    pub fn clear(&mut self) {
        for bucket in self.table.iter_mut() {
            bucket.clear();
        }
        self.size = 0;
        self.treeified = false;
    }

    /// Iterates the entries in `HashMap.entrySet()` order.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.table
            .iter()
            .flat_map(|bucket| bucket.iter().map(|e| (&e.key, &e.value)))
    }

    /// Iterates the entries in `HashMap.entrySet()` order, values mutable.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&K, &mut V)> {
        self.table
            .iter_mut()
            .flat_map(|bucket| bucket.iter_mut().map(|e| (&e.key, &mut e.value)))
    }

    /// Iterates the keys in `HashMap.keySet()` order.
    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.iter().map(|(k, _)| k)
    }

    /// Iterates the values in `HashMap.values()` order.
    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, v)| v)
    }

    /// Consumes the map, yielding its entries in iteration order.
    pub fn into_entries(self) -> impl Iterator<Item = (K, V)> {
        self.table
            .into_iter()
            .flat_map(|bucket| bucket.into_iter().map(|e| (e.key, e.value)))
    }

    /// `HashMap.resize()`; see [`JavaHashMap`] for why walking the old table
    /// in order and appending reproduces Java's split.
    fn resize(&mut self) {
        let old_cap = self.table.len();
        let old_thr = self.threshold;
        let new_cap: usize;
        let mut new_thr: i32 = 0;
        if old_cap > 0 {
            if old_cap >= MAXIMUM_CAPACITY {
                self.threshold = i32::MAX;
                return;
            }
            new_cap = old_cap << 1;
            if new_cap < MAXIMUM_CAPACITY && old_cap >= DEFAULT_INITIAL_CAPACITY {
                new_thr = old_thr << 1;
            }
        } else if old_thr > 0 {
            new_cap = old_thr as usize;
        } else {
            new_cap = DEFAULT_INITIAL_CAPACITY;
            new_thr = (DEFAULT_LOAD_FACTOR * DEFAULT_INITIAL_CAPACITY as f32) as i32;
        }
        if new_thr == 0 {
            let ft = new_cap as f32 * DEFAULT_LOAD_FACTOR;
            new_thr = if new_cap < MAXIMUM_CAPACITY && ft < MAXIMUM_CAPACITY as f32 {
                ft as i32
            } else {
                i32::MAX
            };
        }
        self.threshold = new_thr;
        let old_table = std::mem::take(&mut self.table);
        let mut new_table: Vec<Vec<ObjectEntry<K, V>>> = Vec::with_capacity(new_cap);
        new_table.resize_with(new_cap, Vec::new);
        for bucket in old_table {
            for entry in bucket {
                let index = index_for(entry.hash, new_cap);
                new_table[index].push(entry);
            }
        }
        self.table = new_table;
    }
}

impl<K: JavaHashCode + Eq, V> JavaObjectHashMap<K, V> {
    /// `HashMap.get(Object)`.
    pub fn get(&self, key: &K) -> Option<&V> {
        if self.table.is_empty() {
            return None;
        }
        let hash = spread_hash(key.java_hash_code());
        self.table[index_for(hash, self.table.len())]
            .iter()
            .find(|e| e.hash == hash && e.key == *key)
            .map(|e| &e.value)
    }

    /// `HashMap.get(Object)`, for in-place change.
    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        if self.table.is_empty() {
            return None;
        }
        let hash = spread_hash(key.java_hash_code());
        let n = self.table.len();
        self.table[index_for(hash, n)]
            .iter_mut()
            .find(|e| e.hash == hash && e.key == *key)
            .map(|e| &mut e.value)
    }

    /// `HashMap.containsKey(Object)`.
    pub fn contains_key(&self, key: &K) -> bool {
        self.get(key).is_some()
    }

    /// `HashMap.put(K, V)`, returning the previous value. As in Java, an
    /// existing key keeps its original key object and only the value changes.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        if self.table.is_empty() {
            self.resize();
        }
        let hash = spread_hash(key.java_hash_code());
        let n = self.table.len();
        let bucket = &mut self.table[index_for(hash, n)];
        for entry in bucket.iter_mut() {
            if entry.hash == hash && entry.key == key {
                return Some(std::mem::replace(&mut entry.value, value));
            }
        }
        bucket.push(ObjectEntry { hash, key, value });
        if bucket.len() > TREEIFY_THRESHOLD {
            if n < MIN_TREEIFY_CAPACITY {
                self.resize();
            } else {
                self.treeified = true;
            }
        }
        self.size += 1;
        if self.size as i32 > self.threshold {
            self.resize();
        }
        None
    }

    /// `HashMap.remove(Object)`.
    pub fn remove(&mut self, key: &K) -> Option<V> {
        if self.table.is_empty() {
            return None;
        }
        let hash = spread_hash(key.java_hash_code());
        let n = self.table.len();
        let bucket = &mut self.table[index_for(hash, n)];
        let position = bucket
            .iter()
            .position(|e| e.hash == hash && e.key == *key)?;
        let removed = bucket.remove(position);
        self.size -= 1;
        Some(removed.value)
    }

    /// `HashMap.hashCode()` (`AbstractMap.hashCode`): the sum over the entries
    /// of `key.hashCode() ^ value.hashCode()`, given the values' hash codes.
    pub fn java_hash_code_with(&self, value_hash: impl Fn(&V) -> i32) -> i32 {
        self.iter().fold(0i32, |h, (k, v)| {
            h.wrapping_add(k.java_hash_code() ^ value_hash(v))
        })
    }
}

/// A `java.util.HashSet<E>` with Java's iteration order: a
/// [`JavaObjectHashMap`] whose values are all `HashSet.PRESENT`.
#[derive(Clone)]
pub struct JavaObjectHashSet<K> {
    map: JavaObjectHashMap<K, ()>,
}

impl<K> Default for JavaObjectHashSet<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: fmt::Debug> fmt::Debug for JavaObjectHashSet<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

impl<K> JavaObjectHashSet<K> {
    /// `new HashSet<>()`.
    pub fn new() -> Self {
        Self {
            map: JavaObjectHashMap::new(),
        }
    }

    /// `new HashSet<>(int initialCapacity)`.
    pub fn with_initial_capacity(initial_capacity: i32) -> Self {
        Self {
            map: JavaObjectHashMap::with_initial_capacity(initial_capacity),
        }
    }

    /// `HashSet.size()`.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// `HashSet.isEmpty()`.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// `HashSet.clear()`.
    pub fn clear(&mut self) {
        self.map.clear();
    }

    /// Iterates the elements in `HashSet.iterator()` order.
    pub fn iter(&self) -> impl Iterator<Item = &K> {
        self.map.keys()
    }

    /// Consumes the set, yielding its elements in iteration order.
    pub fn into_elements(self) -> impl Iterator<Item = K> {
        self.map.into_entries().map(|(k, ())| k)
    }
}

impl<K: JavaHashCode + Eq> JavaObjectHashSet<K> {
    /// `HashSet.add(E)`, returning whether the set changed.
    pub fn insert(&mut self, value: K) -> bool {
        self.map.insert(value, ()).is_none()
    }

    /// `HashSet.remove(Object)`, returning whether the set changed.
    pub fn remove(&mut self, value: &K) -> bool {
        self.map.remove(value).is_some()
    }

    /// `HashSet.contains(Object)`.
    pub fn contains(&self, value: &K) -> bool {
        self.map.contains_key(value)
    }

    /// `HashSet.hashCode()` (`AbstractSet.hashCode`): the sum of the elements'
    /// hash codes.
    pub fn java_hash_code(&self) -> i32 {
        self.iter()
            .fold(0i32, |h, k| h.wrapping_add(k.java_hash_code()))
    }
}

impl<K: JavaHashCode + Eq> PartialEq for JavaObjectHashSet<K> {
    /// `AbstractSet.equals`: the same size and every element contained.
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().all(|k| other.contains(k))
    }
}

impl<K: JavaHashCode + Eq> Eq for JavaObjectHashSet<K> {}

impl<K: JavaHashCode + Eq> Extend<K> for JavaObjectHashSet<K> {
    fn extend<I: IntoIterator<Item = K>>(&mut self, iter: I) {
        for k in iter {
            self.insert(k);
        }
    }
}

impl<K: JavaHashCode + Eq> FromIterator<K> for JavaObjectHashSet<K> {
    fn from_iter<I: IntoIterator<Item = K>>(iter: I) -> Self {
        let mut set = Self::new();
        set.extend(iter);
        set
    }
}
