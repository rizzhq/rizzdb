//! Engine-wide MVCC-safe sharded O(1) LRU primary-key row cache (`ADR-0014`).
//!
//! Eliminates the two-tree LSM indirection (`key_tree` `PK -> RowId`, then `row_tree` `RowId -> Row`)
//! on warm primary-key point reads while preserving exact MVCC snapshot isolation and staying
//! strictly bounded inside `LsmConfig::memory_budget`:
//! - One [`RowCache`] is shared across all LSM tables in an engine (`LsmEnv`), with keys scoped
//!   by `[table_id_le: 4][pk_bytes]` so tables cannot collide and `clear()` drops only one table's
//!   entries.
//! - Each `LsmAuthority` holds a [`TableRowCache`] view carrying its own atomic `entries` counter
//!   so cold tables still skip shard locking via the Dekker handshake (`has_entries_for_writer`).
//! - Entries store `(valid_from, commit_ts, RowId, Row)` for the latest committed live version of a key.
//! - `get(key, read_ts)` returns a hit only when `read_ts >= valid_from`; historical snapshots
//!   fall through to the LSM trees.
//! - `LsmAuthority::apply` wraps mutations in an even/odd `write_gen` bracket and updates or
//!   removes any already-cached keys before `visible_ts` advances.
//! - Miss fills check `write_gen` under the shard lock (`insert_if_clean`), so a concurrent
//!   writer can never be overwritten by an older miss fill.
//! - `RowCache::set_effective_capacity` dynamically shrinks/grows capacity and evicts excess
//!   entries immediately when `EngineInner::reconcile_memory_budget` observes resident pressure.

use std::hash::Hasher;

#[cfg(loom)]
use loom::sync::atomic::{AtomicUsize, fence as atomic_fence};
#[cfg(all(shuttle, not(loom)))]
use shuttle::sync::atomic::{AtomicUsize, fence as atomic_fence};
#[cfg(not(any(loom, shuttle)))]
use std::sync::atomic::{AtomicUsize, fence as atomic_fence};

use rizzdb_core::{Row, RowId, Timestamp};
use rizzdb_sync::sync::{Arc, AtomicU64, Mutex, MutexGuard, Ordering, lock};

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

/// Invokes `f` with `[table_id_le: 4][key]` using a 64-byte stack buffer for normal keys
/// (avoiding heap allocation on hot point reads and batch lookups).
#[inline]
fn with_table_key<R>(table_id: u32, key: &[u8], f: impl FnOnce(&[u8]) -> R) -> R {
    const STACK: usize = 64;
    let total = 4 + key.len();
    if total <= STACK {
        let mut buf = [0u8; STACK];
        buf[..4].copy_from_slice(&table_id.to_le_bytes());
        buf[4..total].copy_from_slice(key);
        f(&buf[..total])
    } else {
        let mut buf = Vec::with_capacity(total);
        buf.extend_from_slice(&table_id.to_le_bytes());
        buf.extend_from_slice(key);
        f(&buf)
    }
}

struct Node {
    key: Box<[u8]>,
    owner_entries: Arc<AtomicUsize>,
    valid_from: Timestamp,
    commit_ts: Timestamp,
    row_id: RowId,
    row: Row,
    charge: u64,
    prev: usize,
    next: usize,
}

// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct Shard {
    map: rizzdb_core::FxMap<Box<[u8]>, usize>,
    nodes: Vec<Option<Node>>,
    free: Vec<usize>,
    head: usize,
    tail: usize,
    bytes: u64,
}

impl Default for Shard {
    fn default() -> Self {
        Self {
            map: rizzdb_core::FxMap::new(),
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
    /// without mutating LRU order, returning `(row_id, commit_ts, row)`.
    #[inline]
    fn get_no_lru(
        &self,
        key: &[u8],
        read_ts: Timestamp,
        expected_seq: u64,
    ) -> Option<(RowId, Timestamp, Row)> {
        let &idx = self.map.get(key)?;
        let node = self.nodes[idx].as_ref().expect("mapped node exists");
        if read_ts < node.valid_from || node.row_id.sequence != expected_seq {
            return None;
        }
        Some((node.row_id, node.commit_ts, node.row.clone()))
    }

    /// Inserts or updates `key` and returns `true` if a new node was created (which takes
    /// ownership of the caller's optimistic `+1` `owner_entries` reservation). Any evicted
    /// nodes decrement their own `owner_entries` directly.
    #[allow(clippy::too_many_arguments)]
    fn put(
        &mut self,
        key: &[u8],
        valid_from: Timestamp,
        commit_ts: Timestamp,
        row_id: RowId,
        row: Row,
        charge: u64,
        capacity: u64,
        owner_entries: &Arc<AtomicUsize>,
    ) -> bool {
        if charge > capacity {
            self.remove(key);
            return false;
        }
        let inserted_new = if let Some(&idx) = self.map.get(key) {
            let node = self.nodes[idx].as_mut().expect("mapped node exists");
            if valid_from >= node.valid_from {
                self.bytes = self.bytes - node.charge + charge;
                node.valid_from = valid_from;
                node.commit_ts = commit_ts;
                node.row_id = row_id;
                node.row = row;
                node.charge = charge;
                if idx != self.tail {
                    self.unlink(idx);
                    self.push_tail(idx);
                }
            }
            false
        } else {
            let boxed: Box<[u8]> = key.into();
            let node = Node {
                key: boxed.clone(),
                owner_entries: Arc::clone(owner_entries),
                valid_from,
                commit_ts,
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
            true
        };
        self.evict_to(capacity);
        inserted_new
    }

    fn update_if_present(
        &mut self,
        key: &[u8],
        commit_ts: Timestamp,
        value: Option<(RowId, Row)>,
        capacity: u64,
    ) {
        let Some(&idx) = self.map.get(key) else {
            return;
        };
        match value {
            Some((row_id, row)) => {
                let charge = estimate_charge(key, &row);
                if charge > capacity {
                    self.remove(key);
                    return;
                }
                let node = self.nodes[idx].as_mut().expect("mapped node exists");
                self.bytes = self.bytes - node.charge + charge;
                node.valid_from = commit_ts;
                node.commit_ts = commit_ts;
                node.row_id = row_id;
                node.row = row;
                node.charge = charge;
                if idx != self.tail {
                    self.unlink(idx);
                    self.push_tail(idx);
                }
                self.evict_to(capacity);
            }
            None => {
                self.remove(key);
            }
        }
    }

    fn remove(&mut self, key: &[u8]) -> bool {
        let Some(idx) = self.map.remove(key) else {
            return false;
        };
        self.unlink(idx);
        let node = self.nodes[idx].take().expect("mapped node exists");
        node.owner_entries.fetch_sub(1, Ordering::Relaxed);
        self.free.push(idx);
        self.bytes -= node.charge;
        true
    }

    fn evict_to(&mut self, capacity: u64) {
        while self.bytes > capacity && self.head != NONE {
            let lru = self.head;
            self.unlink(lru);
            let node = self.nodes[lru].take().expect("head node exists");
            self.map.remove(&node.key);
            node.owner_entries.fetch_sub(1, Ordering::Relaxed);
            self.free.push(lru);
            self.bytes -= node.charge;
        }
    }

    /// Removes every entry belonging to `table_prefix` (`table_id.to_le_bytes()`) in this shard
    /// without touching other tables' cached entries.
    fn clear_table(&mut self, table_prefix: [u8; 4]) {
        let mut cur = self.head;
        while cur != NONE {
            let (next, matches) = {
                let n = self.nodes[cur].as_ref().expect("valid node index");
                (n.next, n.key.starts_with(&table_prefix))
            };
            if matches {
                self.unlink(cur);
                let node = self.nodes[cur].take().expect("valid node index");
                self.map.remove(&node.key);
                node.owner_entries.fetch_sub(1, Ordering::Relaxed);
                self.free.push(cur);
                self.bytes -= node.charge;
            }
            cur = next;
        }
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

/// Engine-wide bounded 16-shard MVCC-safe LRU row cache shared across all LSM tables (`ADR-0014`).
pub struct RowCache {
    shards: Box<[Mutex<Shard>]>,
    max_capacity: u64,
    shard_capacity: AtomicU64,
    used_bytes: AtomicU64,
    memory_slot: rizzdb_core::MemorySlot,
}

impl RowCache {
    /// Creates a new shared row cache with `capacity_bytes` maximum budget (`0` disables caching),
    /// reporting live charged bytes to `memory_slot` (`MemoryClass::Cache`).
    pub fn new(capacity_bytes: u64, memory_slot: rizzdb_core::MemorySlot) -> Self {
        let shard_capacity = capacity_bytes / (SHARDS as u64);
        let shards = if shard_capacity == 0 {
            Vec::new().into_boxed_slice()
        } else {
            (0..SHARDS).map(|_| Mutex::new(Shard::default())).collect()
        };
        Self {
            shards,
            max_capacity: shard_capacity.saturating_mul(SHARDS as u64),
            shard_capacity: AtomicU64::new(shard_capacity),
            used_bytes: AtomicU64::new(0),
            memory_slot,
        }
    }

    /// Creates a per-table view backed by this shared engine-wide cache.
    pub(crate) fn for_table(shared: &Arc<Self>, table_id: u32) -> TableRowCache {
        TableRowCache {
            shared: Arc::clone(shared),
            table_id,
            entries: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Whether the row cache is currently enabled (non-zero shard capacity).
    #[inline]
    pub fn enabled(&self) -> bool {
        !self.shards.is_empty() && self.shard_capacity.load(Ordering::Relaxed) > 0
    }

    /// Total bytes currently charged across all shards of this shared cache.
    #[allow(dead_code)]
    pub fn used_bytes(&self) -> u64 {
        self.used_bytes.load(Ordering::Relaxed)
    }

    /// Current effective total capacity in bytes across all shards.
    #[allow(dead_code)]
    pub fn effective_capacity(&self) -> u64 {
        self.shard_capacity
            .load(Ordering::Relaxed)
            .saturating_mul(SHARDS as u64)
    }

    /// Adjusts the effective total capacity (clamped to the configured maximum) and immediately
    /// evicts excess cached entries across all shards (`ADR-0014`).
    pub fn set_effective_capacity(&self, capacity_bytes: u64) {
        let _pause = rizzdb_core::QueryAllocScope::pause();
        if self.shards.is_empty() {
            return;
        }
        let clamped = capacity_bytes.min(self.max_capacity);
        let new_shard_cap = clamped / (SHARDS as u64);
        if self.shard_capacity.load(Ordering::Acquire) == new_shard_cap {
            return;
        }
        let prev = self.shard_capacity.swap(new_shard_cap, Ordering::AcqRel);
        if new_shard_cap < prev {
            for shard in &self.shards {
                let mut s = lock(shard);
                let before = s.bytes;
                s.evict_to(new_shard_cap);
                self.adjust_used_bytes(before, s.bytes);
            }
        }
    }

    #[inline]
    fn adjust_used_bytes(&self, before: u64, after: u64) {
        if after == before {
            return;
        }
        let now = if after > before {
            self.used_bytes
                .fetch_add(after - before, Ordering::Relaxed)
                .saturating_add(after - before)
        } else {
            self.used_bytes
                .fetch_sub(before - after, Ordering::Relaxed)
                .saturating_sub(before - after)
        };
        self.memory_slot.set(now);
    }

    #[inline]
    fn shard(&self, table_key: &[u8]) -> MutexGuard<'_, Shard> {
        lock(&self.shards[shard_index(table_key)])
    }
}

/// Per-table handle into the engine-wide shared [`RowCache`].
///
/// Tracks the exact count of live and in-flight entries belonging to `table_id` so writes on
/// tables with zero cached rows skip shard locking via the Dekker handshake (`has_entries_for_writer`).
pub(crate) struct TableRowCache {
    shared: Arc<RowCache>,
    table_id: u32,
    entries: Arc<AtomicUsize>,
}

impl TableRowCache {
    #[inline]
    pub(crate) fn enabled(&self) -> bool {
        self.shared.enabled()
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.load(Ordering::Relaxed) == 0
    }

    /// The table's live and in-flight entries: at most this many keys of a lookup hit.
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.entries.load(Ordering::Relaxed)
    }

    /// Writer-side check paired with `write_gen.fetch_add(1, SeqCst)` and `insert_if_clean`'s
    /// `entries.fetch_add(1, Relaxed)` -> `fence(SeqCst)` -> `write_gen.load(Acquire)` Dekker
    /// handshake: guarantees that a concurrent reader populating an initially empty table cache
    /// either observes the bumped `write_gen` and aborts its insert, or is observed here so the
    /// writer invalidates it.
    #[inline]
    pub(crate) fn has_entries_for_writer(&self) -> bool {
        if self.shared.shards.is_empty() {
            return false;
        }
        atomic_fence(Ordering::SeqCst);
        self.entries.load(Ordering::Acquire) != 0
    }

    /// Returns the cached `(RowId, Row)` if present and valid for `read_ts`.
    #[inline]
    pub(crate) fn get(&self, key: &[u8], read_ts: Timestamp) -> Option<(RowId, Row)> {
        if !self.shared.enabled() || self.entries.load(Ordering::Relaxed) == 0 {
            return None;
        }
        with_table_key(self.table_id, key, |tk| {
            self.shared.shard(tk).get(tk, read_ts)
        })
    }

    /// Shard-batched, scan-resistant lookup for range scans: groups `specs`
    /// `(key_start, key_len, expected_seq)` in `arena` by shard, locks each touched shard at most
    /// once, and populates `out[i]` with `(row_id, commit_ts, row)` without mutating LRU order.
    /// Returns the number of cache hits.
    pub(crate) fn get_batch(
        &self,
        arena: &[u8],
        specs: &[(usize, usize, u64)],
        read_ts: Timestamp,
        out: &mut [Option<(RowId, Timestamp, Row)>],
    ) -> usize {
        debug_assert_eq!(specs.len(), out.len());
        let n = specs.len();
        if n == 0 || !self.shared.enabled() || self.entries.load(Ordering::Relaxed) == 0 {
            return 0;
        }
        if n == 1 {
            let (start, len, seq) = specs[0];
            let key = &arena[start..start + len];
            return with_table_key(self.table_id, key, |tk| {
                if let Some(hit) = self.shared.shard(tk).get_no_lru(tk, read_ts, seq) {
                    out[0] = Some(hit);
                    1
                } else {
                    0
                }
            });
        }
        let mut counts = [0usize; SHARDS];
        let mut shard_of = Vec::with_capacity(n);
        for &(start, len, _) in specs {
            let key = &arena[start..start + len];
            let s = with_table_key(self.table_id, key, shard_index);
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
            let shard = lock(&self.shared.shards[s]);
            for &i in &order[starts[s]..end] {
                let (start, len, seq) = specs[i];
                let key = &arena[start..start + len];
                let hit =
                    with_table_key(self.table_id, key, |tk| shard.get_no_lru(tk, read_ts, seq));
                if let Some(hit) = hit {
                    out[i] = Some(hit);
                    hits += 1;
                }
            }
        }
        hits
    }

    /// Populates `key` on a read miss only if `write_gen` has not changed since before the
    /// miss read started.
    ///
    /// Announces the pending fill with `entries.fetch_add(1, Relaxed)` -> `fence(SeqCst)` *before*
    /// reading `write_gen.load(Acquire)` while holding the shard lock, closing both the
    /// unlock-to-count scheduling window and StoreLoad reordering against `LsmAuthority::apply`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn insert_if_clean(
        &self,
        key: &[u8],
        valid_from: Timestamp,
        commit_ts: Timestamp,
        row_id: RowId,
        row: Row,
        write_gen: &AtomicU64,
        expected_gen: u64,
    ) {
        let _pause = rizzdb_core::QueryAllocScope::pause();
        if self.shared.shards.is_empty() {
            return;
        }
        let fast_cap = self.shared.shard_capacity.load(Ordering::Acquire);
        if fast_cap == 0 {
            return;
        }
        with_table_key(self.table_id, key, |tk| {
            let charge = estimate_charge(tk, &row);
            if charge > fast_cap {
                return;
            }
            let mut s = self.shared.shard(tk);
            let shard_cap = self.shared.shard_capacity.load(Ordering::Acquire);
            if shard_cap == 0 || charge > shard_cap {
                return;
            }
            self.entries.fetch_add(1, Ordering::Relaxed);
            atomic_fence(Ordering::SeqCst);
            if write_gen.load(Ordering::Acquire) != expected_gen {
                self.entries.fetch_sub(1, Ordering::Relaxed);
                return;
            }
            let before = s.bytes;
            let inserted_new = s.put(
                tk,
                valid_from,
                commit_ts,
                row_id,
                row,
                charge,
                shard_cap,
                &self.entries,
            );
            if !inserted_new {
                self.entries.fetch_sub(1, Ordering::Relaxed);
            }
            self.shared.adjust_used_bytes(before, s.bytes);
        });
    }

    /// Updates or removes `key` if it is already cached (called by `LsmAuthority::apply`).
    /// Cold keys that are not cached are ignored to avoid bulk-load overhead.
    pub(crate) fn update_if_present(
        &self,
        key: &[u8],
        commit_ts: Timestamp,
        value: Option<(RowId, Row)>,
    ) {
        let _pause = rizzdb_core::QueryAllocScope::pause();
        if self.shared.shards.is_empty() || self.entries.load(Ordering::Acquire) == 0 {
            return;
        }
        with_table_key(self.table_id, key, |tk| {
            let mut s = self.shared.shard(tk);
            let shard_cap = self.shared.shard_capacity.load(Ordering::Acquire);
            let before = s.bytes;
            s.update_if_present(tk, commit_ts, value, shard_cap);
            self.shared.adjust_used_bytes(before, s.bytes);
        });
    }

    /// Drops all cached entries belonging to this table (called on schema change / DDL / bulk
    /// load under an odd `write_gen`, and on `LsmAuthority::drop`) without evicting other tables.
    pub(crate) fn clear(&self) {
        let _pause = rizzdb_core::QueryAllocScope::pause();
        if self.shared.shards.is_empty() {
            return;
        }
        atomic_fence(Ordering::SeqCst);
        if self.entries.load(Ordering::Acquire) == 0 {
            return;
        }
        let prefix = self.table_id.to_le_bytes();
        for shard in &self.shared.shards {
            let mut s = lock(shard);
            let before = s.bytes;
            s.clear_table(prefix);
            self.shared.adjust_used_bytes(before, s.bytes);
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use rizzdb_core::Value;

    fn test_slot() -> rizzdb_core::MemorySlot {
        rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache)
    }

    #[test]
    fn mvcc_validity_invalidation_and_write_gen_guard() {
        let shared = Arc::new(RowCache::new(64 * 1024, test_slot()));
        let cache = RowCache::for_table(&shared, 1);
        let wgen = AtomicU64::new(0);
        let k = b"key-1";
        let r1 = Row::new(vec![Value::Int64(1), Value::Int64(100)]);
        let r2 = Row::new(vec![Value::Int64(1), Value::Int64(200)]);

        cache.insert_if_clean(
            k,
            Timestamp::new(5),
            Timestamp::new(3),
            RowId::new(1),
            r1.clone(),
            &wgen,
            0,
        );
        // Older snapshot misses; snapshot >= 5 hits.
        assert!(cache.get(k, Timestamp::new(4)).is_none());
        assert_eq!(cache.get(k, Timestamp::new(5)), Some((RowId::new(1), r1)));

        // Concurrent write_gen mismatch blocks stale insert.
        wgen.store(2, Ordering::Release);
        cache.insert_if_clean(
            k,
            Timestamp::new(6),
            Timestamp::new(6),
            RowId::new(1),
            r2.clone(),
            &wgen,
            0,
        );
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
        assert_eq!(shared.used_bytes(), 0);
    }

    #[test]
    fn get_batch_respects_mvcc_seq_and_shards() {
        let shared = Arc::new(RowCache::new(256 * 1024, test_slot()));
        let cache = RowCache::for_table(&shared, 7);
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
                    Timestamp::new(1 + i),
                    RowId::new(i + 1),
                    row,
                    &wgen,
                    0,
                );
            }
            let start = arena.len();
            arena.extend_from_slice(&key);
            // Request wrong seq for i == 4 to verify seq check.
            let expected_seq = if i == 4 { 999 } else { i + 1 };
            specs.push((start, key.len(), expected_seq));
        }
        // Snapshot ts = 25: even keys with 10 + i <= 25 (i in 0,2,4,6,8,10,12,14) except i==4 (wrong seq).
        let mut out = vec![None; specs.len()];
        let hits = cache.get_batch(&arena, &specs, Timestamp::new(25), &mut out);
        assert_eq!(hits, 7);
        for (i, slot) in out.iter().enumerate() {
            let i_u64 = i as u64;
            let expect_hit = i_u64.is_multiple_of(2) && i_u64 != 4 && 10 + i_u64 <= 25;
            assert_eq!(slot.is_some(), expect_hit, "key {i}");
            if let Some((rid, commit_ts, row)) = slot {
                assert_eq!(*rid, RowId::new(i_u64 + 1));
                assert_eq!(*commit_ts, Timestamp::new(1 + i_u64));
                assert_eq!(row.values()[0], Value::Int64(i_u64 as i64));
            }
        }
    }

    #[test]
    fn shared_row_cache_isolates_tables_bounds_memory_and_shrinks() {
        let cap = 64 * 1024u64;
        let shared = Arc::new(RowCache::new(cap, test_slot()));
        let t1 = RowCache::for_table(&shared, 1);
        let t2 = RowCache::for_table(&shared, 2);
        let wgen = AtomicU64::new(0);
        let payload = "x".repeat(512);

        for i in 0u64..200 {
            let k = i.to_be_bytes();
            let r1 = Row::new(vec![
                Value::Int64(i as i64),
                Value::Text(payload.clone().into()),
            ]);
            let r2 = Row::new(vec![
                Value::Int64((i + 1000) as i64),
                Value::Text(payload.clone().into()),
            ]);
            t1.insert_if_clean(
                &k,
                Timestamp::new(1),
                Timestamp::new(1),
                RowId::new(i),
                r1,
                &wgen,
                0,
            );
            t2.insert_if_clean(
                &k,
                Timestamp::new(1),
                Timestamp::new(1),
                RowId::new(i + 1000),
                r2,
                &wgen,
                0,
            );
        }
        assert!(
            shared.used_bytes() <= cap,
            "used={} > cap={}",
            shared.used_bytes(),
            cap
        );
        assert!(shared.used_bytes() > 0);

        // Clearing t1 leaves t2 intact.
        t1.clear();
        assert!(t1.is_empty());
        assert!(!t2.is_empty());

        // Dynamic capacity reduction evicts immediately and drops to 0 at 0.
        shared.set_effective_capacity(16 * 1024);
        assert!(shared.used_bytes() <= 16 * 1024);
        shared.set_effective_capacity(0);
        assert_eq!(shared.used_bytes(), 0);
        assert!(t2.is_empty());
        assert!(!shared.enabled());

        // Restoring capacity re-enables caching cleanly.
        shared.set_effective_capacity(cap);
        assert!(shared.enabled());
        t1.insert_if_clean(
            b"restored",
            Timestamp::new(1),
            Timestamp::new(1),
            RowId::new(1),
            Row::new(vec![Value::Int64(42)]),
            &wgen,
            0,
        );
        assert!(t1.get(b"restored", Timestamp::new(1)).is_some());
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn empty_cache_concurrent_fill_never_retains_superseded_or_deleted_row() {
        let k = b"hot-pk";
        let old_row = Row::new(vec![Value::Int64(1), Value::Int64(10)]);
        let new_row = Row::new(vec![Value::Int64(1), Value::Int64(20)]);
        for iter in 0..200u64 {
            let shared = Arc::new(RowCache::new(64 * 1024, test_slot()));
            let cache = std::sync::Arc::new(RowCache::for_table(&shared, 1));
            let wgen = std::sync::Arc::new(AtomicU64::new(0));
            let c_reader = std::sync::Arc::clone(&cache);
            let w_reader = std::sync::Arc::clone(&wgen);
            let r_old = old_row.clone();
            let delete_case = iter % 2 == 0;
            let r_new = new_row.clone();

            let reader = std::thread::spawn(move || {
                c_reader.insert_if_clean(
                    k,
                    Timestamp::new(1),
                    Timestamp::new(1),
                    RowId::new(1),
                    r_old,
                    &w_reader,
                    0,
                );
            });
            wgen.fetch_add(1, Ordering::SeqCst);
            if cache.has_entries_for_writer() {
                let next = if delete_case {
                    None
                } else {
                    Some((RowId::new(1), r_new.clone()))
                };
                cache.update_if_present(k, Timestamp::new(2), next);
            }
            wgen.fetch_add(1, Ordering::Release);
            reader.join().unwrap();

            let got = cache.get(k, Timestamp::new(2));
            if delete_case {
                assert!(got.is_none(), "iter {iter}: deleted row lingered in cache");
                assert!(cache.is_empty(), "iter {iter}: entries counter drifted");
            } else if let Some((_, row)) = got {
                assert_eq!(
                    row.values()[1],
                    Value::Int64(20),
                    "iter {iter}: stale superseded row lingered in cache"
                );
            }
        }
    }

    #[test]
    fn clear_with_aborted_insert_keeps_entries_exact() {
        let shared = Arc::new(RowCache::new(64 * 1024, test_slot()));
        let cache = RowCache::for_table(&shared, 1);
        let wgen = AtomicU64::new(0);
        let k = b"k";
        let r = Row::new(vec![Value::Int64(1)]);
        cache.insert_if_clean(
            k,
            Timestamp::new(1),
            Timestamp::new(1),
            RowId::new(1),
            r.clone(),
            &wgen,
            0,
        );
        assert!(!cache.is_empty());

        // Bumped write_gen causes insert_if_clean to roll back its reservation cleanly.
        wgen.fetch_add(1, Ordering::SeqCst);
        cache.insert_if_clean(
            b"k2",
            Timestamp::new(1),
            Timestamp::new(1),
            RowId::new(2),
            r,
            &wgen,
            0,
        );
        cache.clear();
        wgen.fetch_add(1, Ordering::SeqCst);
        assert!(cache.is_empty());
        assert_eq!(cache.entries.load(Ordering::SeqCst), 0);
        assert_eq!(shared.used_bytes(), 0);
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use loom::thread;
    use rizzdb_core::Value;

    fn test_slot() -> rizzdb_core::MemorySlot {
        rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache)
    }

    /// Exhaustive loom proof that populating an initially empty `TableRowCache` concurrently with
    /// an `LsmAuthority::apply` update or delete can never leave the stale row visible at
    /// `commit_ts`.
    #[test]
    fn loom_row_cache_empty_fast_path_coherency() {
        for delete_case in [false, true] {
            loom::model(move || {
                let shared = Arc::new(RowCache::new(64 * 1024, test_slot()));
                let cache = Arc::new(RowCache::for_table(&shared, 1));
                let wgen = Arc::new(AtomicU64::new(0));
                let c_reader = Arc::clone(&cache);
                let w_reader = Arc::clone(&wgen);

                let reader = thread::spawn(move || {
                    let old_row = Row::new(vec![Value::Int64(1), Value::Int64(10)]);
                    c_reader.insert_if_clean(
                        b"pk",
                        Timestamp::new(1),
                        Timestamp::new(1),
                        RowId::new(1),
                        old_row,
                        &w_reader,
                        0,
                    );
                });

                wgen.fetch_add(1, Ordering::SeqCst);
                if cache.has_entries_for_writer() {
                    let next = if delete_case {
                        None
                    } else {
                        Some((
                            RowId::new(1),
                            Row::new(vec![Value::Int64(1), Value::Int64(20)]),
                        ))
                    };
                    cache.update_if_present(b"pk", Timestamp::new(2), next);
                }
                wgen.fetch_add(1, Ordering::SeqCst);

                reader.join().unwrap();

                let got = cache.get(b"pk", Timestamp::new(2));
                if delete_case {
                    assert!(got.is_none(), "deleted row survived in RowCache");
                    assert_eq!(cache.entries.load(Ordering::SeqCst), 0);
                } else if let Some((_, row)) = got {
                    assert_eq!(
                        row.values()[1],
                        Value::Int64(20),
                        "superseded row survived in RowCache"
                    );
                    assert_eq!(cache.entries.load(Ordering::SeqCst), 1);
                } else {
                    assert_eq!(cache.entries.load(Ordering::SeqCst), 0);
                }
            });
        }
    }

    /// Exhaustive loom proof that `TableRowCache::clear` racing `insert_if_clean` never leaves a
    /// stale entry and never underflows the `entries` counter.
    #[test]
    fn loom_row_cache_clear_concurrent_with_insert() {
        loom::model(|| {
            let shared = Arc::new(RowCache::new(64 * 1024, test_slot()));
            let cache = Arc::new(RowCache::for_table(&shared, 1));
            let wgen = Arc::new(AtomicU64::new(0));
            let c_reader = Arc::clone(&cache);
            let w_reader = Arc::clone(&wgen);

            let reader = thread::spawn(move || {
                let old_row = Row::new(vec![Value::Int64(1)]);
                c_reader.insert_if_clean(
                    b"pk",
                    Timestamp::new(1),
                    Timestamp::new(1),
                    RowId::new(1),
                    old_row,
                    &w_reader,
                    0,
                );
            });

            wgen.fetch_add(1, Ordering::SeqCst);
            cache.clear();
            wgen.fetch_add(1, Ordering::SeqCst);

            reader.join().unwrap();

            assert!(cache.get(b"pk", Timestamp::new(2)).is_none());
            assert_eq!(cache.entries.load(Ordering::SeqCst), 0);
        });
    }
}
