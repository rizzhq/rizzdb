//! Shared intrusive O(1) LRU index (`LruIndex`) with unlock-before-free semantics (`ADR-0122`).
//!
//! Backs both [`crate::BlockCache`] and `rizzdb_store::lsm::RowCache`, eliminating their
//! duplicated sharded-LRU logic and ensuring replaced, removed, and evicted values are always
//! returned to callers to drop **outside** shard mutexes.

use std::borrow::Borrow;
use std::hash::Hash;

use rizzdb_core::FxMap;

const LRU_NONE: usize = usize::MAX;

struct LruNode<K, V> {
    key: K,
    value: V,
    charged: u64,
    prev: usize,
    next: usize,
}

/// Per-shard O(1) intrusive LRU map + doubly-linked list (`head` = LRU, `tail` = MRU) with
/// unlock-before-free semantics (`ADR-0122`).
///
/// Every mutating method that discards cached entries returns them to the caller so heavy values
/// (`Arc<Block>`, `Row`, `Box<[u8]>`, etc.) are always dropped **after** releasing the shard mutex.
pub struct LruIndex<K, V> {
    map: FxMap<K, usize>,
    nodes: Vec<Option<LruNode<K, V>>>,
    free: Vec<usize>,
    head: usize,
    tail: usize,
    bytes: u64,
}

impl<K, V> Default for LruIndex<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V> LruIndex<K, V> {
    /// Creates an empty LRU index.
    #[must_use]
    pub fn new() -> Self {
        Self {
            map: FxMap::new(),
            nodes: Vec::new(),
            free: Vec::new(),
            head: LRU_NONE,
            tail: LRU_NONE,
            bytes: 0,
        }
    }

    /// Total charged bytes currently tracked in this shard.
    #[inline]
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    #[inline]
    fn map_heap_bytes(map_cap: usize) -> usize {
        if map_cap == 0 {
            0
        } else {
            // `FxMap` (`OpenTable`) allocates power-of-two bucket arrays (minimum 8 buckets) at
            // 7/10 load factor with `Vec<u8>` control bytes and `Vec<Option<(K, usize)>>` slots.
            let buckets = map_cap
                .saturating_mul(10)
                .div_ceil(7)
                .max(8)
                .next_power_of_two();
            buckets.saturating_mul(std::mem::size_of::<Option<(K, usize)>>().saturating_add(1))
        }
    }

    /// Approximate live heap bytes owned by this index's backing containers (`nodes`, `free`, and
    /// `map` bucket/control-byte table), excluding the cached `K`/`V` heap payloads themselves
    /// (`ADR-0113`, `ADR-0122`).
    #[must_use]
    pub fn container_heap_bytes(&self) -> u64 {
        let nodes_bytes = self
            .nodes
            .capacity()
            .saturating_mul(std::mem::size_of::<Option<LruNode<K, V>>>());
        let free_bytes = self
            .free
            .capacity()
            .saturating_mul(std::mem::size_of::<usize>());
        let map_bytes = Self::map_heap_bytes(self.map.capacity());
        nodes_bytes
            .saturating_add(free_bytes)
            .saturating_add(map_bytes) as u64
    }

    /// Minimum backing-container heap bytes of a non-empty [`LruIndex`] (1 entry: 4-slot `nodes`
    /// allocation + 8-bucket `FxMap` table).
    #[must_use]
    pub fn min_non_empty_container_bytes() -> u64 {
        let nodes_bytes = 4usize.saturating_mul(std::mem::size_of::<Option<LruNode<K, V>>>());
        let map_bytes = Self::map_heap_bytes(1);
        nodes_bytes.saturating_add(map_bytes) as u64
    }

    /// Projected backing-container heap growth in bytes for the next [`Self::insert`], allowing
    /// callers to pre-evict LRU entries so freed slots are reused instead of doubling containers
    /// past a shard memory budget (`ADR-0113`, `ADR-0122`).
    #[must_use]
    pub fn projected_insert_growth(&self, replacing_existing: bool) -> u64 {
        if replacing_existing {
            return 0;
        }
        let nodes_growth = if self.free.is_empty() && self.nodes.len() == self.nodes.capacity() {
            let added_cap = if self.nodes.capacity() == 0 {
                4
            } else {
                self.nodes.capacity()
            };
            added_cap.saturating_mul(std::mem::size_of::<Option<LruNode<K, V>>>())
        } else {
            0
        };
        let map_growth = if self.map.len() == self.map.capacity() {
            let cur = Self::map_heap_bytes(self.map.capacity());
            let next = Self::map_heap_bytes(self.map.len().saturating_add(1));
            next.saturating_sub(cur)
        } else {
            0
        };
        nodes_growth.saturating_add(map_growth) as u64
    }

    /// Number of live entries currently stored in this shard.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether this shard holds zero entries.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    #[inline]
    fn shrink_if_empty(&mut self) {
        if self.map.is_empty()
            && (!self.nodes.is_empty()
                || self.nodes.capacity() > 0
                || self.free.capacity() > 0
                || self.map.capacity() > 0)
        {
            self.nodes = Vec::new();
            self.free = Vec::new();
            self.map = FxMap::new();
            self.head = LRU_NONE;
            self.tail = LRU_NONE;
        }
    }

    /// Compacts sparse backing arenas (`nodes`, `free`, and `map`) with 4× hysteresis when live
    /// entries drop far below capacity, preserving exact LRU (`head -> tail`) order without
    /// cloning keys (`ADR-0113`, `ADR-0122`).
    ///
    /// Returns `true` if compaction or empty-arena release reclaimed backing memory.
    pub fn compact_if_sparse(&mut self) -> bool
    where
        K: Eq + Hash,
    {
        let live = self.map.len();
        if live == 0 {
            let was_allocated = !self.nodes.is_empty()
                || self.nodes.capacity() > 0
                || self.free.capacity() > 0
                || self.map.capacity() > 0;
            self.shrink_if_empty();
            return was_allocated;
        }
        let sparse = (self.nodes.capacity() >= 16
            && live.saturating_mul(4) <= self.nodes.capacity())
            || (self.map.capacity() >= 16 && live.saturating_mul(4) <= self.map.capacity())
            || (self.free.capacity() >= 16 && live.saturating_mul(4) <= self.free.capacity());
        if !sparse {
            return false;
        }
        let mut new_nodes: Vec<Option<LruNode<K, V>>> = Vec::with_capacity(live.max(4));
        let mut new_map: FxMap<K, usize> = FxMap::with_capacity(live);
        let mut cur = self.head;
        let mut prev = LRU_NONE;
        while cur != LRU_NONE {
            let mut node = self.nodes[cur].take().expect("valid lru node index");
            let next = node.next;
            let (map_key, _) = self
                .map
                .remove_entry(&node.key)
                .expect("mapped lru node exists");
            let new_idx = new_nodes.len();
            node.prev = prev;
            node.next = LRU_NONE;
            if prev != LRU_NONE {
                new_nodes[prev].as_mut().expect("valid compacted prev").next = new_idx;
            }
            new_nodes.push(Some(node));
            new_map.insert(map_key, new_idx);
            prev = new_idx;
            cur = next;
        }
        debug_assert_eq!(new_nodes.len(), live);
        debug_assert_eq!(new_map.len(), live);
        self.head = 0;
        self.tail = live - 1;
        self.nodes = new_nodes;
        self.free = Vec::new();
        self.map = new_map;
        true
    }

    #[inline]
    fn unlink(&mut self, idx: usize) {
        let (prev, next) = {
            let n = self.nodes[idx].as_ref().expect("valid lru node index");
            (n.prev, n.next)
        };
        if prev != LRU_NONE {
            self.nodes[prev].as_mut().expect("valid lru prev").next = next;
        } else {
            self.head = next;
        }
        if next != LRU_NONE {
            self.nodes[next].as_mut().expect("valid lru next").prev = prev;
        } else {
            self.tail = prev;
        }
        let n = self.nodes[idx].as_mut().expect("valid lru node index");
        n.prev = LRU_NONE;
        n.next = LRU_NONE;
    }

    #[inline]
    fn push_tail(&mut self, idx: usize) {
        let old_tail = self.tail;
        {
            let n = self.nodes[idx].as_mut().expect("valid lru node index");
            n.prev = old_tail;
            n.next = LRU_NONE;
        }
        if old_tail != LRU_NONE {
            self.nodes[old_tail].as_mut().expect("valid lru tail").next = idx;
        } else {
            self.head = idx;
        }
        self.tail = idx;
    }

    /// Reconciles the most recently used (tail) entry's charge using `reconcile(value, old_charge)`
    /// and returns the caller-computed metadata delta if a tail entry exists.
    pub fn reconcile_tail<R>(&mut self, reconcile: impl FnOnce(&V, u64) -> (u64, R)) -> Option<R> {
        let idx = self.tail;
        if idx == LRU_NONE {
            return None;
        }
        let (old_charge, new_charge, extra) = {
            let n = self.nodes[idx].as_mut().expect("valid lru tail");
            let old = n.charged;
            let (now, extra) = reconcile(&n.value, old);
            n.charged = now;
            (old, now, extra)
        };
        self.bytes = self.bytes - old_charge + new_charge;
        Some(extra)
    }

    /// Looks up `key` without mutating LRU order.
    #[inline]
    pub fn peek<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q> + Eq + Hash,
        Q: Hash + Eq + ?Sized,
    {
        let &idx = self.map.get(key)?;
        self.nodes[idx].as_ref().map(|n| &n.value)
    }

    /// Looks up `key` without mutating LRU order, returning `(&value, recorded_charge)`.
    #[inline]
    pub fn peek_with_charge<Q>(&self, key: &Q) -> Option<(&V, u64)>
    where
        K: Borrow<Q> + Eq + Hash,
        Q: Hash + Eq + ?Sized,
    {
        let &idx = self.map.get(key)?;
        self.nodes[idx].as_ref().map(|n| (&n.value, n.charged))
    }

    /// Looks up `key`, promotes it to MRU, and passes `(&mut value, old_charge)` to `on_hit` which
    /// returns `(new_charge, result)`.
    pub fn touch_with<Q, R>(
        &mut self,
        key: &Q,
        on_hit: impl FnOnce(&mut V, u64) -> (u64, R),
    ) -> Option<R>
    where
        K: Borrow<Q> + Eq + Hash,
        Q: Hash + Eq + ?Sized,
    {
        let &idx = self.map.get(key)?;
        if idx != self.tail {
            self.unlink(idx);
            self.push_tail(idx);
        }
        let (old_charge, new_charge, res) = {
            let n = self.nodes[idx].as_mut().expect("mapped lru node exists");
            let old = n.charged;
            let (now, res) = on_hit(&mut n.value, old);
            n.charged = now;
            (old, now, res)
        };
        self.bytes = self.bytes - old_charge + new_charge;
        Some(res)
    }

    /// Looks up `key` and invokes `on_hit(&mut value, old_charge)` returning
    /// `(promote_to_mru, new_charge, result)` without removing the entry.
    pub fn get_mut_with<Q, R>(
        &mut self,
        key: &Q,
        on_hit: impl FnOnce(&mut V, u64) -> (bool, u64, R),
    ) -> Option<R>
    where
        K: Borrow<Q> + Eq + Hash,
        Q: Hash + Eq + ?Sized,
    {
        let &idx = self.map.get(key)?;
        let (promote, old_charge, new_charge, res) = {
            let n = self.nodes[idx].as_mut().expect("mapped lru node exists");
            let old = n.charged;
            let (promote, now, res) = on_hit(&mut n.value, old);
            n.charged = now;
            (promote, old, now, res)
        };
        self.bytes = self.bytes - old_charge + new_charge;
        if promote && idx != self.tail {
            self.unlink(idx);
            self.push_tail(idx);
        }
        Some(res)
    }

    /// Inserts `(key, value)` with `charged` bytes at the MRU tail, returning any replaced
    /// `(old_value, old_charged)` to be dropped outside the shard lock.
    pub fn insert(&mut self, key: K, value: V, charged: u64) -> Option<(V, u64)>
    where
        K: Eq + Hash + Clone,
    {
        if let Some(&idx) = self.map.get(&key) {
            if idx != self.tail {
                self.unlink(idx);
                self.push_tail(idx);
            }
            let node = self.nodes[idx].as_mut().expect("mapped lru node exists");
            let old_val = std::mem::replace(&mut node.value, value);
            let old_charged = std::mem::replace(&mut node.charged, charged);
            self.bytes = self.bytes - old_charged + charged;
            return Some((old_val, old_charged));
        }
        let node = LruNode {
            key: key.clone(),
            value,
            charged,
            prev: LRU_NONE,
            next: LRU_NONE,
        };
        let idx = if let Some(slot) = self.free.pop() {
            self.nodes[slot] = Some(node);
            slot
        } else {
            let slot = self.nodes.len();
            self.nodes.push(Some(node));
            slot
        };
        self.push_tail(idx);
        self.map.insert(key, idx);
        self.bytes += charged;
        None
    }

    fn remove_inner<Q>(&mut self, key: &Q) -> Option<(V, u64)>
    where
        K: Borrow<Q> + Eq + Hash,
        Q: Hash + Eq + ?Sized,
    {
        let idx = self.map.remove(key)?;
        self.unlink(idx);
        let node = self.nodes[idx].take().expect("mapped lru node exists");
        if !self.map.is_empty() {
            self.free.push(idx);
        }
        self.bytes -= node.charged;
        Some((node.value, node.charged))
    }

    /// Removes `key` if present and returns `(value, charged)` to be dropped outside the lock.
    pub fn remove<Q>(&mut self, key: &Q) -> Option<(V, u64)>
    where
        K: Borrow<Q> + Eq + Hash,
        Q: Hash + Eq + ?Sized,
    {
        let removed = self.remove_inner(key)?;
        self.shrink_if_empty();
        Some(removed)
    }

    /// Removes every entry whose key satisfies `pred` and returns all removed `(value, charged)`
    /// pairs to be dropped outside the shard lock.
    pub fn remove_where(&mut self, pred: impl Fn(&K) -> bool) -> Vec<(V, u64)>
    where
        K: Eq + Hash,
    {
        let mut removed = Vec::new();
        let mut cur = self.head;
        while cur != LRU_NONE {
            let (next, matches) = {
                let n = self.nodes[cur].as_ref().expect("valid lru node index");
                (n.next, pred(&n.key))
            };
            if matches {
                self.unlink(cur);
                let node = self.nodes[cur].take().expect("valid lru node index");
                self.map.remove(&node.key);
                if !self.map.is_empty() {
                    self.free.push(cur);
                }
                self.bytes -= node.charged;
                removed.push((node.value, node.charged));
            }
            cur = next;
        }
        self.shrink_if_empty();
        removed
    }

    /// Removes and returns the least-recently-used `(value, charged)` entry, shrinking backing
    /// containers when the last entry is removed (`ADR-0122`).
    pub fn pop_lru(&mut self) -> Option<(V, u64)>
    where
        K: Eq + Hash,
    {
        let lru = self.head;
        if lru == LRU_NONE {
            return None;
        }
        self.unlink(lru);
        let node = self.nodes[lru].take().expect("lru head exists");
        self.map.remove(&node.key);
        if !self.map.is_empty() {
            self.free.push(lru);
        }
        self.bytes -= node.charged;
        self.shrink_if_empty();
        Some((node.value, node.charged))
    }

    /// Evicts least-recently-used entries until `self.bytes <= capacity` (or all entries when
    /// `capacity == 0`, including zero-charge entries), returning evicted `(value, charged)` pairs
    /// to be dropped outside the shard lock.
    pub fn evict_to(&mut self, capacity: u64) -> Vec<(V, u64)>
    where
        K: Eq + Hash,
    {
        if capacity > 0 && self.bytes <= capacity {
            return Vec::new();
        }
        let mut evicted = Vec::new();
        while self.head != LRU_NONE && (capacity == 0 || self.bytes > capacity) {
            let lru = self.head;
            self.unlink(lru);
            let node = self.nodes[lru].take().expect("lru head exists");
            self.map.remove(&node.key);
            if !self.map.is_empty() {
                self.free.push(lru);
            }
            self.bytes -= node.charged;
            evicted.push((node.value, node.charged));
        }
        self.shrink_if_empty();
        evicted
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn min_non_empty_container_bytes_matches_eight_bucket_floor() {
        let mut single = LruIndex::<u64, u64>::new();
        single.insert(1, 10, 8);
        assert_eq!(
            LruIndex::<u64, u64>::min_non_empty_container_bytes(),
            single.container_heap_bytes(),
            "1-entry LruIndex must match 4-slot nodes + 8-bucket FxMap floor"
        );
    }

    #[test]
    fn compact_if_sparse_reclaims_dead_arenas_and_preserves_lru_order() {
        let mut lru = LruIndex::<u64, u64>::new();
        let total = 200_000u64;
        for i in 0..total {
            lru.insert(i, i * 10, 16);
        }
        let peak_containers = lru.container_heap_bytes();
        assert!(peak_containers > 10 * 1024 * 1024);

        // Evict all but the 128 hottest entries without emptying the index.
        let keep = 128u64;
        for _ in 0..(total - keep) {
            assert!(lru.pop_lru().is_some());
        }
        assert_eq!(lru.len(), keep as usize);
        // Before compaction, arenas retain peak capacity plus the grown free-list.
        assert!(lru.container_heap_bytes() >= peak_containers);

        // Compaction reclaims >99% of dead backing memory and is idempotent.
        assert!(lru.compact_if_sparse());
        let after = lru.container_heap_bytes();
        assert!(
            after < 64 * 1024,
            "expected compacted containers < 64 KiB, got {after}"
        );
        assert!(!lru.compact_if_sparse(), "second call must be a no-op");

        // Exact LRU order (oldest remaining = total - keep .. total) must be preserved.
        for expected in (total - keep)..total {
            let (val, charged) = lru.pop_lru().expect("remaining entry");
            assert_eq!(val, expected * 10);
            assert_eq!(charged, 16);
        }
        assert!(lru.is_empty());
        assert_eq!(lru.container_heap_bytes(), 0);
    }
}
