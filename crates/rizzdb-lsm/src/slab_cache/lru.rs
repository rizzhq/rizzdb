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
// mem-bounded: accounted via MemorySlot / MemoryArbitrator and bounded by shard capacity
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
        let replaced = self.remove(&key);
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
        replaced
    }

    /// Removes `key` if present and returns `(value, charged)` to be dropped outside the lock.
    pub fn remove<Q>(&mut self, key: &Q) -> Option<(V, u64)>
    where
        K: Borrow<Q> + Eq + Hash,
        Q: Hash + Eq + ?Sized,
    {
        let idx = self.map.remove(key)?;
        self.unlink(idx);
        let node = self.nodes[idx].take().expect("mapped lru node exists");
        self.free.push(idx);
        self.bytes -= node.charged;
        Some((node.value, node.charged))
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
                self.free.push(cur);
                self.bytes -= node.charged;
                removed.push((node.value, node.charged));
            }
            cur = next;
        }
        removed
    }

    /// Evicts least-recently-used entries until `self.bytes <= capacity`, returning evicted
    /// `(value, charged)` pairs to be dropped outside the shard lock.
    pub fn evict_to(&mut self, capacity: u64) -> Vec<(V, u64)>
    where
        K: Eq + Hash,
    {
        if self.bytes <= capacity {
            return Vec::new();
        }
        let mut evicted = Vec::new();
        while self.bytes > capacity && self.head != LRU_NONE {
            let lru = self.head;
            self.unlink(lru);
            let node = self.nodes[lru].take().expect("lru head exists");
            self.map.remove(&node.key);
            self.free.push(lru);
            self.bytes -= node.charged;
            evicted.push((node.value, node.charged));
        }
        evicted
    }
}
