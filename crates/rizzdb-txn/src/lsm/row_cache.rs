//! MVCC-safe sharded O(1) LRU primary-key row cache.
//!
//! Eliminates the two-tree LSM indirection (`key_tree` `PK -> RowId`, then `row_tree` `RowId -> Row`)
//! on warm primary-key point reads while preserving exact MVCC snapshot isolation:
//! - Entries store `(valid_from, RowId, Row)` for the latest committed live version of a key.
//! - `get(key, read_ts)` returns a hit only when `read_ts >= valid_from`; historical snapshots
//!   fall through to the LSM trees.
//! - `LsmAuthority::apply` wraps mutations in an even/odd `write_gen` bracket and updates or
//!   removes any already-cached keys before `visible_ts` advances.
//! - Miss fills check `write_gen` under the shard lock (`insert_if_clean`), so a concurrent
//!   writer can never be overwritten by an older miss fill.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use rizzdb_core::{Row, RowId, Timestamp};

const SHARDS: usize = 16;
const NONE: usize = usize::MAX;

#[derive(Default)]
struct BytesHasher(u64);

impl Hasher for BytesHasher {
    #[inline]
    fn finish(&self) -> u64 {
        // splitmix64 finalizer: mixes high bits (where big-endian integer keys differ) into
        // low bits used by HashMap bucket indexing and shard_index.
        let mut z = self.0;
        z ^= z >> 30;
        z = z.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z ^= z >> 27;
        z = z.wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        let (chunks, rem) = bytes.as_chunks::<8>();
        for &c in chunks {
            let v = u64::from_le_bytes(c);
            h = (h ^ v).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        for &b in rem {
            h = (h ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        self.0 = h;
    }
}

#[derive(Clone, Copy, Default)]
struct BytesHashBuilder;

impl BuildHasher for BytesHashBuilder {
    type Hasher = BytesHasher;

    #[inline]
    fn build_hasher(&self) -> BytesHasher {
        BytesHasher(0x9e37_79b9_7f4a_7c15)
    }
}

struct Node {
    key: Box<[u8]>,
    valid_from: Timestamp,
    row_id: RowId,
    row: Row,
    charge: u64,
    prev: usize,
    next: usize,
}

struct Shard {
    map: HashMap<Box<[u8]>, usize, BytesHashBuilder>,
    nodes: Vec<Option<Node>>,
    free: Vec<usize>,
    head: usize,
    tail: usize,
    bytes: u64,
}

impl Default for Shard {
    fn default() -> Self {
        Self {
            map: HashMap::with_hasher(BytesHashBuilder),
            nodes: Vec::new(),
            free: Vec::new(),
            head: NONE,
            tail: NONE,
            bytes: 0,
        }
    }
}

impl Shard {
    #[inline]
    fn unlink(&mut self, idx: usize) {
        let (prev, next) = {
            let n = self.nodes[idx].as_ref().expect("valid node index");
            (n.prev, n.next)
        };
        if prev != NONE {
            self.nodes[prev].as_mut().expect("valid prev").next = next;
        } else {
            self.head = next;
        }
        if next != NONE {
            self.nodes[next].as_mut().expect("valid next").prev = prev;
        } else {
            self.tail = prev;
        }
        let n = self.nodes[idx].as_mut().expect("valid node index");
        n.prev = NONE;
        n.next = NONE;
    }

    #[inline]
    fn push_tail(&mut self, idx: usize) {
        let old_tail = self.tail;
        {
            let n = self.nodes[idx].as_mut().expect("valid node index");
            n.prev = old_tail;
            n.next = NONE;
        }
        if old_tail != NONE {
            self.nodes[old_tail].as_mut().expect("valid tail").next = idx;
        } else {
            self.head = idx;
        }
        self.tail = idx;
    }

    fn get(&mut self, key: &[u8], read_ts: Timestamp) -> Option<(RowId, Row)> {
        let &idx = self.map.get(key)?;
        let node = self.nodes[idx].as_ref().expect("mapped node exists");
        if read_ts < node.valid_from {
            return None;
        }
        let res = (node.row_id, node.row.clone());
        if idx != self.tail {
            self.unlink(idx);
            self.push_tail(idx);
        }
        Some(res)
    }

    /// Scan-resistant read-only lookup: verifies `read_ts >= valid_from` and matching `seq`
    /// without mutating LRU order.
    #[inline]
    fn get_no_lru(
        &self,
        key: &[u8],
        read_ts: Timestamp,
        expected_seq: u64,
    ) -> Option<(RowId, Row)> {
        let &idx = self.map.get(key)?;
        let node = self.nodes[idx].as_ref().expect("mapped node exists");
        if read_ts < node.valid_from || node.row_id.sequence != expected_seq {
            return None;
        }
        Some((node.row_id, node.row.clone()))
    }

    /// Inserts or updates `key` and returns the net delta in entry count (`-1`, `0`, or `+1` minus evictions).
    fn put(
        &mut self,
        key: &[u8],
        valid_from: Timestamp,
        row_id: RowId,
        row: Row,
        charge: u64,
        capacity: u64,
    ) -> isize {
        if charge > capacity {
            return if self.remove(key) { -1 } else { 0 };
        }
        let mut delta: isize = 0;
        if let Some(&idx) = self.map.get(key) {
            let node = self.nodes[idx].as_mut().expect("mapped node exists");
            if valid_from >= node.valid_from {
                self.bytes = self.bytes - node.charge + charge;
                node.valid_from = valid_from;
                node.row_id = row_id;
                node.row = row;
                node.charge = charge;
                if idx != self.tail {
                    self.unlink(idx);
                    self.push_tail(idx);
                }
            }
        } else {
            let boxed: Box<[u8]> = key.into();
            let node = Node {
                key: boxed.clone(),
                valid_from,
                row_id,
                row,
                charge,
                prev: NONE,
                next: NONE,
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
            self.map.insert(boxed, idx);
            self.bytes += charge;
            delta += 1;
        }
        delta -= self.evict_to(capacity) as isize;
        delta
    }

    fn update_if_present(
        &mut self,
        key: &[u8],
        commit_ts: Timestamp,
        value: Option<(RowId, Row)>,
        capacity: u64,
    ) -> isize {
        let Some(&idx) = self.map.get(key) else {
            return 0;
        };
        match value {
            Some((row_id, row)) => {
                let charge = estimate_charge(key, &row);
                if charge > capacity {
                    return if self.remove(key) { -1 } else { 0 };
                }
                let node = self.nodes[idx].as_mut().expect("mapped node exists");
                self.bytes = self.bytes - node.charge + charge;
                node.valid_from = commit_ts;
                node.row_id = row_id;
                node.row = row;
                node.charge = charge;
                if idx != self.tail {
                    self.unlink(idx);
                    self.push_tail(idx);
                }
                -(self.evict_to(capacity) as isize)
            }
            None => {
                if self.remove(key) {
                    -1
                } else {
                    0
                }
            }
        }
    }

    fn remove(&mut self, key: &[u8]) -> bool {
        let Some(idx) = self.map.remove(key) else {
            return false;
        };
        self.unlink(idx);
        let node = self.nodes[idx].take().expect("mapped node exists");
        self.free.push(idx);
        self.bytes -= node.charge;
        true
    }

    fn evict_to(&mut self, capacity: u64) -> usize {
        let mut evicted = 0;
        while self.bytes > capacity && self.head != NONE {
            let lru = self.head;
            self.unlink(lru);
            let node = self.nodes[lru].take().expect("head node exists");
            self.map.remove(&node.key);
            self.free.push(lru);
            self.bytes -= node.charge;
            evicted += 1;
        }
        evicted
    }

    fn clear(&mut self) -> usize {
        let n = self.map.len();
        self.map.clear();
        self.nodes.clear();
        self.free.clear();
        self.head = NONE;
        self.tail = NONE;
        self.bytes = 0;
        n
    }
}

fn estimate_charge(key: &[u8], row: &Row) -> u64 {
    let row_bytes = rizzdb_log::codec::row_len(row) as u64;
    // Key bytes (stored twice: map + node) + row payload + fixed struct/slot overhead.
    (key.len() as u64) * 2 + row_bytes + 128
}

#[inline]
fn shard_index(key: &[u8]) -> usize {
    let mut h = BytesHasher(0x9e37_79b9_7f4a_7c15);
    h.write(key);
    #[allow(clippy::cast_possible_truncation)]
    let i = (h.finish() as usize) & (SHARDS - 1);
    i
}

/// Bounded 16-shard MVCC-safe LRU row cache.
pub(crate) struct RowCache {
    shards: Box<[Mutex<Shard>]>,
    shard_capacity: u64,
    /// Approximate number of cached entries across all shards (fast-path skip when 0).
    entries: AtomicUsize,
}

impl RowCache {
    /// Creates a new row cache with `capacity_bytes` total budget (`0` disables caching).
    pub(crate) fn new(capacity_bytes: u64) -> Self {
        let shard_capacity = capacity_bytes / (SHARDS as u64);
        let shards = if shard_capacity == 0 {
            Vec::new().into_boxed_slice()
        } else {
            // lock: leaf (sharded RowCache)
            (0..SHARDS).map(|_| Mutex::new(Shard::default())).collect()
        };
        Self {
            shards,
            shard_capacity,
            entries: AtomicUsize::new(0),
        }
    }

    #[inline]
    pub(crate) fn enabled(&self) -> bool {
        self.shard_capacity > 0
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.load(Ordering::Relaxed) == 0
    }

    #[inline]
    fn shard(&self, key: &[u8]) -> MutexGuard<'_, Shard> {
        self.shards[shard_index(key)]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn apply_delta(&self, delta: isize) {
        if delta > 0 {
            self.entries.fetch_add(delta as usize, Ordering::Relaxed);
        } else if delta < 0 {
            self.entries
                .fetch_sub(delta.unsigned_abs(), Ordering::Relaxed);
        }
    }

    /// Returns the cached `(RowId, Row)` if present and valid for `read_ts`.
    #[inline]
    pub(crate) fn get(&self, key: &[u8], read_ts: Timestamp) -> Option<(RowId, Row)> {
        if self.shard_capacity == 0 || self.entries.load(Ordering::Relaxed) == 0 {
            return None;
        }
        self.shard(key).get(key, read_ts)
    }

    /// Shard-batched, scan-resistant lookup for range scans: groups `specs`
    /// `(key_start, key_len, expected_seq)` in `arena` by shard, locks each touched shard at most
    /// once, and populates `out[i]` without mutating LRU order. Returns the number of cache hits.
    pub(crate) fn get_batch(
        &self,
        arena: &[u8],
        specs: &[(u32, u32, u64)],
        read_ts: Timestamp,
        out: &mut [Option<(RowId, Row)>],
    ) -> usize {
        debug_assert_eq!(specs.len(), out.len());
        let n = specs.len();
        if n == 0 || self.shard_capacity == 0 || self.entries.load(Ordering::Relaxed) == 0 {
            return 0;
        }
        if n == 1 {
            let (start, len, seq) = specs[0];
            let key = &arena[start as usize..(start + len) as usize];
            if let Some(hit) = self.shard(key).get_no_lru(key, read_ts, seq) {
                out[0] = Some(hit);
                return 1;
            }
            return 0;
        }
        let mut counts = [0usize; SHARDS];
        let mut shard_of = Vec::with_capacity(n);
        for &(start, len, _) in specs {
            let key = &arena[start as usize..(start + len) as usize];
            let s = shard_index(key);
            counts[s] += 1;
            shard_of.push(s as u8);
        }
        let mut starts = [0usize; SHARDS];
        let mut sum = 0;
        for s in 0..SHARDS {
            starts[s] = sum;
            sum += counts[s];
        }
        let mut cursor = starts;
        let mut order = vec![0usize; n];
        for (i, &s) in shard_of.iter().enumerate() {
            let idx = s as usize;
            order[cursor[idx]] = i;
            cursor[idx] += 1;
        }
        let mut hits = 0;
        for s in 0..SHARDS {
            let end = cursor[s];
            if starts[s] == end {
                continue;
            }
            let shard = self.shards[s]
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for &i in &order[starts[s]..end] {
                let (start, len, seq) = specs[i];
                let key = &arena[start as usize..(start + len) as usize];
                if let Some(hit) = shard.get_no_lru(key, read_ts, seq) {
                    out[i] = Some(hit);
                    hits += 1;
                }
            }
        }
        hits
    }

    /// Populates `key` on a read miss only if `write_gen` has not changed since before the
    /// miss read started.
    pub(crate) fn insert_if_clean(
        &self,
        key: &[u8],
        valid_from: Timestamp,
        row_id: RowId,
        row: Row,
        write_gen: &AtomicU64,
        expected_gen: u64,
    ) {
        if self.shard_capacity == 0 {
            return;
        }
        let charge = estimate_charge(key, &row);
        if charge > self.shard_capacity {
            return;
        }
        let delta = {
            let mut s = self.shard(key);
            if write_gen.load(Ordering::Acquire) != expected_gen {
                return;
            }
            s.put(key, valid_from, row_id, row, charge, self.shard_capacity)
        };
        self.apply_delta(delta);
    }

    /// Updates or removes `key` if it is already cached (called by `LsmAuthority::apply`).
    /// Cold keys that are not cached are ignored to avoid bulk-load overhead.
    pub(crate) fn update_if_present(
        &self,
        key: &[u8],
        commit_ts: Timestamp,
        value: Option<(RowId, Row)>,
    ) {
        if self.shard_capacity == 0 || self.entries.load(Ordering::Relaxed) == 0 {
            return;
        }
        let delta = {
            let mut s = self.shard(key);
            s.update_if_present(key, commit_ts, value, self.shard_capacity)
        };
        self.apply_delta(delta);
    }

    /// Drops all cached entries (called on schema change / DDL).
    pub(crate) fn clear(&self) {
        if self.shard_capacity == 0 {
            return;
        }
        for shard in &self.shards {
            let mut s = shard.lock().unwrap_or_else(PoisonError::into_inner);
            s.clear();
        }
        self.entries.store(0, Ordering::Relaxed);
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use rizzdb_core::Value;

    #[test]
    fn mvcc_validity_invalidation_and_write_gen_guard() {
        let cache = RowCache::new(64 * 1024);
        let wgen = AtomicU64::new(0);
        let k = b"key-1";
        let r1 = Row::new(vec![Value::Int64(1), Value::Int64(100)]);
        let r2 = Row::new(vec![Value::Int64(1), Value::Int64(200)]);

        cache.insert_if_clean(k, Timestamp::new(5), RowId::new(1), r1.clone(), &wgen, 0);
        // Older snapshot misses; snapshot >= 5 hits.
        assert!(cache.get(k, Timestamp::new(4)).is_none());
        assert_eq!(cache.get(k, Timestamp::new(5)), Some((RowId::new(1), r1)));

        // Concurrent write_gen mismatch blocks stale insert.
        wgen.store(2, Ordering::Release);
        cache.insert_if_clean(k, Timestamp::new(6), RowId::new(1), r2.clone(), &wgen, 0);
        assert_eq!(
            cache.get(k, Timestamp::new(6)).unwrap().1.values()[1],
            Value::Int64(100)
        );

        // Apply update advances valid_from to 10; snapshot 9 misses, snapshot 10 sees r2.
        cache.update_if_present(k, Timestamp::new(10), Some((RowId::new(1), r2.clone())));
        assert!(cache.get(k, Timestamp::new(9)).is_none());
        assert_eq!(cache.get(k, Timestamp::new(10)), Some((RowId::new(1), r2)));

        // Apply delete removes from cache.
        cache.update_if_present(k, Timestamp::new(11), None);
        assert!(cache.get(k, Timestamp::new(11)).is_none());
        assert!(cache.is_empty());
    }

    #[test]
    fn get_batch_respects_mvcc_seq_and_shards() {
        let cache = RowCache::new(256 * 1024);
        let wgen = AtomicU64::new(0);
        let mut arena = Vec::new();
        let mut specs = Vec::new();
        for i in 0u64..40 {
            let key = i.to_be_bytes();
            let row = Row::new(vec![Value::Int64(i as i64)]);
            if i.is_multiple_of(2) {
                cache.insert_if_clean(
                    &key,
                    Timestamp::new(10 + i),
                    RowId::new(i + 1),
                    row,
                    &wgen,
                    0,
                );
            }
            let start = arena.len() as u32;
            arena.extend_from_slice(&key);
            // Request wrong seq for i == 4 to verify seq check.
            let expected_seq = if i == 4 { 999 } else { i + 1 };
            specs.push((start, key.len() as u32, expected_seq));
        }
        // Snapshot ts = 25: even keys with 10 + i <= 25 (i in 0,2,4,6,8,10,12,14) except i==4 (wrong seq).
        let mut out = vec![None; specs.len()];
        let hits = cache.get_batch(&arena, &specs, Timestamp::new(25), &mut out);
        assert_eq!(hits, 7);
        for (i, slot) in out.iter().enumerate() {
            let i_u64 = i as u64;
            let expect_hit = i_u64.is_multiple_of(2) && i_u64 != 4 && 10 + i_u64 <= 25;
            assert_eq!(slot.is_some(), expect_hit, "key {i}");
            if let Some((rid, row)) = slot {
                assert_eq!(*rid, RowId::new(i_u64 + 1));
                assert_eq!(row.values()[0], Value::Int64(i_u64 as i64));
            }
        }
    }
}
