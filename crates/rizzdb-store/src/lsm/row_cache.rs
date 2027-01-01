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
use rizzdb_sync::locks::{RankedMutex, RankedMutexGuard, rank};
use rizzdb_sync::sync::{Arc, AtomicU64, Ordering};

const SHARDS: usize = 16;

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

struct RowEntry {
    owner_entries: Arc<AtomicUsize>,
    valid_from: Timestamp,
    commit_ts: Timestamp,
    row_id: RowId,
    row: Row,
}

#[derive(Default)]
struct Shard {
    lru: rizzdb_lsm::LruIndex<Box<[u8]>, RowEntry>,
}

impl Shard {
    #[inline]
    fn memory_bytes(&self) -> u64 {
        self.lru
            .bytes()
            .saturating_add(self.lru.container_heap_bytes())
    }

    fn get(&mut self, key: &[u8], read_ts: Timestamp) -> Option<(RowId, Row)> {
        self.lru
            .get_mut_with(key, |entry, charge| {
                if read_ts < entry.valid_from {
                    (false, charge, None)
                } else {
                    (true, charge, Some((entry.row_id, entry.row.clone())))
                }
            })
            .flatten()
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
        let entry = self.lru.peek(key)?;
        if read_ts < entry.valid_from || entry.row_id.sequence != expected_seq {
            return None;
        }
        Some((entry.row_id, entry.commit_ts, entry.row.clone()))
    }

    /// Inserts or updates `key`, taking `*row` only if stored and returning
    /// `(inserted_new, dropped_entries)` so callers drop both unconsumed and replaced/evicted
    /// [`Row`] payloads **outside** the shard mutex (`ADR-0113`, `ADR-0122`).
    #[allow(clippy::too_many_arguments)]
    fn put(
        &mut self,
        key: &[u8],
        valid_from: Timestamp,
        commit_ts: Timestamp,
        row_id: RowId,
        row: &mut Option<Row>,
        charge: u64,
        capacity: u64,
        owner_entries: &Arc<AtomicUsize>,
    ) -> (bool, Vec<RowEntry>) {
        let min_entry_mem = charge.saturating_add(
            rizzdb_lsm::LruIndex::<Box<[u8]>, RowEntry>::min_non_empty_container_bytes(),
        );
        if capacity == 0 || min_entry_mem > capacity {
            let removed = self.remove(key).into_iter().collect();
            return (false, removed);
        }
        let mut to_drop = Vec::new();
        let inserted_new = if let Some(replaced_row) = self.lru.get_mut_with(key, |entry, old_c| {
            if valid_from >= entry.valid_from {
                let incoming = row.take().expect("incoming row");
                entry.valid_from = valid_from;
                entry.commit_ts = commit_ts;
                entry.row_id = row_id;
                let old_row = std::mem::replace(&mut entry.row, incoming);
                (true, charge, Some(old_row))
            } else {
                (false, old_c, None)
            }
        }) {
            if let Some(old_row) = replaced_row {
                to_drop.push(RowEntry {
                    owner_entries: Arc::clone(owner_entries),
                    valid_from,
                    commit_ts,
                    row_id,
                    row: old_row,
                });
            }
            false
        } else {
            // Pre-evict LRU entries before inserting so `LruIndex` reuses freed `nodes`/`map`
            // slots instead of doubling backing containers past `capacity`.
            self.lru.compact_if_sparse();
            while !self.lru.is_empty() {
                let growth = self.lru.projected_insert_growth(false);
                let projected = self
                    .memory_bytes()
                    .saturating_add(charge)
                    .saturating_add(growth);
                if projected <= capacity {
                    break;
                }
                let Some((evicted, _)) = self.lru.pop_lru() else {
                    break;
                };
                evicted.owner_entries.fetch_sub(1, Ordering::Relaxed);
                to_drop.push(evicted);
                self.lru.compact_if_sparse();
            }
            let entry = RowEntry {
                owner_entries: Arc::clone(owner_entries),
                valid_from,
                commit_ts,
                row_id,
                row: row.take().expect("incoming row"),
            };
            if let Some((old, _)) = self.lru.insert(key.into(), entry, charge) {
                old.owner_entries.fetch_sub(1, Ordering::Relaxed);
                to_drop.push(old);
            }
            true
        };
        to_drop.extend(self.evict_to_memory(capacity));
        (inserted_new, to_drop)
    }

    /// Updates or removes `key` if cached, taking `*value` only on an actual in-place update and
    /// returning replaced/removed/evicted entries so all [`Row`] drops happen **outside** the
    /// shard mutex (`ADR-0113`, `ADR-0122`).
    fn update_if_present(
        &mut self,
        key: &[u8],
        commit_ts: Timestamp,
        value: &mut Option<(RowId, Row)>,
        capacity: u64,
    ) -> Vec<RowEntry> {
        let Some(existing_owner) = self.lru.peek(key).map(|e| Arc::clone(&e.owner_entries)) else {
            return Vec::new();
        };
        let mut to_drop = Vec::new();
        match value.as_ref() {
            Some((_, row_ref)) => {
                let charge = estimate_charge(key, row_ref);
                let min_entry_mem = charge.saturating_add(rizzdb_lsm::LruIndex::<
                    Box<[u8]>,
                    RowEntry,
                >::min_non_empty_container_bytes(
                ));
                if capacity == 0 || min_entry_mem > capacity {
                    if let Some(removed) = self.remove(key) {
                        to_drop.push(removed);
                    }
                    return to_drop;
                }
                let (row_id, row) = value.take().expect("value present");
                if let Some(old_row) = self.lru.get_mut_with(key, |entry, _| {
                    entry.valid_from = commit_ts;
                    entry.commit_ts = commit_ts;
                    entry.row_id = row_id;
                    let old = std::mem::replace(&mut entry.row, row);
                    (true, charge, old)
                }) {
                    to_drop.push(RowEntry {
                        owner_entries: existing_owner,
                        valid_from: commit_ts,
                        commit_ts,
                        row_id,
                        row: old_row,
                    });
                }
                to_drop.extend(self.evict_to_memory(capacity));
            }
            None => {
                if let Some(removed) = self.remove(key) {
                    to_drop.push(removed);
                }
            }
        }
        to_drop
    }

    fn remove(&mut self, key: &[u8]) -> Option<RowEntry> {
        let (entry, _) = self.lru.remove(key)?;
        self.lru.compact_if_sparse();
        entry.owner_entries.fetch_sub(1, Ordering::Relaxed);
        Some(entry)
    }

    /// Evicts least-recently-used entries until total shard memory (`payload + LruIndex
    /// containers`) is at most `capacity` (or all entries when `capacity == 0`), compacting sparse
    /// backing arenas before and periodically during eviction (`ADR-0113`, `ADR-0122`).
    fn evict_to_memory(&mut self, capacity: u64) -> Vec<RowEntry> {
        if capacity > 0 && self.memory_bytes() <= capacity {
            return Vec::new();
        }
        if capacity > 0 {
            self.lru.compact_if_sparse();
            if self.memory_bytes() <= capacity {
                return Vec::new();
            }
        }
        let mut out = Vec::new();
        let mut evicted_since_compact = 0usize;
        while !self.lru.is_empty() && (capacity == 0 || self.memory_bytes() > capacity) {
            let Some((entry, _)) = self.lru.pop_lru() else {
                break;
            };
            entry.owner_entries.fetch_sub(1, Ordering::Relaxed);
            out.push(entry);
            if capacity > 0 {
                evicted_since_compact += 1;
                if evicted_since_compact >= 64 || self.lru.len() <= 32 {
                    evicted_since_compact = 0;
                    if self.lru.compact_if_sparse() && self.memory_bytes() <= capacity {
                        break;
                    }
                }
            }
        }
        if capacity > 0 {
            self.lru.compact_if_sparse();
        }
        out
    }

    /// Removes every entry belonging to `table_prefix` (`table_id.to_le_bytes()`) in this shard
    /// without touching other tables' cached entries, returning them to drop outside the lock.
    fn clear_table(&mut self, table_prefix: [u8; 4]) -> Vec<RowEntry> {
        let removed = self.lru.remove_where(|k| k.starts_with(&table_prefix));
        self.lru.compact_if_sparse();
        let mut out = Vec::with_capacity(removed.len());
        for (entry, _) in removed {
            entry.owner_entries.fetch_sub(1, Ordering::Relaxed);
            out.push(entry);
        }
        out
    }
}

fn estimate_charge(key: &[u8], row: &Row) -> u64 {
    let row_bytes = rizzdb_log::codec::row_len(row) as u64;
    // Key heap bytes (stored twice: map + node) + row payload; backing `LruIndex` container
    // allocations (`nodes`, `free`, `map`) are charged directly via `container_heap_bytes()`.
    (key.len() as u64) * 2 + row_bytes
}

#[inline]
fn shard_index(key: &[u8]) -> usize {
    let mut h = BytesHasher(0x9e37_79b9_7f4a_7c15);
    h.write(key);
    #[allow(clippy::cast_possible_truncation)]
    let i = (h.finish() as usize) & (SHARDS - 1);
    i
}

/// Engine-wide bounded 16-shard MVCC-safe LRU row cache shared across all LSM tables (`ADR-0014`,
/// `ADR-0122`).
pub struct RowCache {
    shards: Box<[RankedMutex<Shard, { rank::LEAF }>]>,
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
            (0..SHARDS)
                .map(|_| RankedMutex::new(Shard::default()))
                .collect()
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
    pub fn used_bytes(&self) -> u64 {
        self.used_bytes.load(Ordering::Relaxed)
    }

    /// Current effective total capacity in bytes across all shards.
    pub fn effective_capacity(&self) -> u64 {
        self.shard_capacity
            .load(Ordering::Relaxed)
            .saturating_mul(SHARDS as u64)
    }

    /// Adjusts the effective total capacity (clamped to the configured maximum) and immediately
    /// evicts excess cached entries across all shards, dropping evicted rows **outside** shard
    /// locks (`ADR-0014`, `ADR-0122`).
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
                let evicted = {
                    let mut s = shard.lock();
                    let before = s.memory_bytes();
                    let cap = self.shard_capacity.load(Ordering::Acquire);
                    let evicted = if (cap == 0 && !s.lru.is_empty()) || s.memory_bytes() > cap {
                        s.evict_to_memory(cap)
                    } else {
                        s.lru.compact_if_sparse();
                        Vec::new()
                    };
                    self.adjust_used_bytes(before, s.memory_bytes());
                    evicted
                };
                drop(evicted);
            }
        }
    }

    #[inline]
    fn adjust_used_bytes(&self, before: u64, after: u64) {
        if after == before {
            return;
        }
        if after > before {
            let delta = after - before;
            self.used_bytes.fetch_add(delta, Ordering::Relaxed);
            self.memory_slot.add(delta);
        } else {
            let delta = before - after;
            self.used_bytes.fetch_sub(delta, Ordering::Relaxed);
            self.memory_slot.sub(delta);
        }
    }

    #[inline]
    fn shard(&self, table_key: &[u8]) -> RankedMutexGuard<'_, Shard, { rank::LEAF }> {
        self.shards[shard_index(table_key)].lock()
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
            let shard = self.shared.shards[s].lock();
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
    /// miss read started. Evicted, replaced, and unconsumed rows are all dropped **outside** the
    /// shard mutex.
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
        let mut row = Some(row);
        with_table_key(self.table_id, key, |tk| {
            let charge = estimate_charge(tk, row.as_ref().expect("incoming row"));
            let min_entry_mem = charge.saturating_add(
                rizzdb_lsm::LruIndex::<Box<[u8]>, RowEntry>::min_non_empty_container_bytes(),
            );
            if min_entry_mem > fast_cap {
                return;
            }
            let dropped = {
                let mut s = self.shared.shard(tk);
                let shard_cap = self.shared.shard_capacity.load(Ordering::Acquire);
                if shard_cap == 0 || min_entry_mem > shard_cap {
                    return;
                }
                self.entries.fetch_add(1, Ordering::Relaxed);
                atomic_fence(Ordering::SeqCst);
                if write_gen.load(Ordering::Acquire) != expected_gen {
                    self.entries.fetch_sub(1, Ordering::Relaxed);
                    return;
                }
                let before = s.memory_bytes();
                let (inserted_new, dropped) = s.put(
                    tk,
                    valid_from,
                    commit_ts,
                    row_id,
                    &mut row,
                    charge,
                    shard_cap,
                    &self.entries,
                );
                if !inserted_new {
                    self.entries.fetch_sub(1, Ordering::Relaxed);
                }
                self.shared.adjust_used_bytes(before, s.memory_bytes());
                dropped
            };
            drop(dropped);
        });
        drop(row);
    }

    /// Updates or removes `key` if it is already cached (called by `LsmAuthority::apply`).
    /// Cold keys that are not cached are ignored to avoid bulk-load overhead; unconsumed,
    /// replaced, and evicted rows are all freed **outside** the shard mutex.
    pub(crate) fn update_if_present(
        &self,
        key: &[u8],
        commit_ts: Timestamp,
        mut value: Option<(RowId, Row)>,
    ) {
        let _pause = rizzdb_core::QueryAllocScope::pause();
        if self.shared.shards.is_empty() || self.entries.load(Ordering::Acquire) == 0 {
            return;
        }
        with_table_key(self.table_id, key, |tk| {
            let dropped = {
                let mut s = self.shared.shard(tk);
                let shard_cap = self.shared.shard_capacity.load(Ordering::Acquire);
                let before = s.memory_bytes();
                let dropped = s.update_if_present(tk, commit_ts, &mut value, shard_cap);
                self.shared.adjust_used_bytes(before, s.memory_bytes());
                dropped
            };
            drop(dropped);
        });
        drop(value);
    }

    /// Drops all cached entries belonging to this table (called on schema change / DDL / bulk
    /// load under an odd `write_gen`, and on `LsmAuthority::drop`) without evicting other tables,
    /// freeing removed rows **outside** shard mutexes.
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
            let removed = {
                let mut s = shard.lock();
                let before = s.memory_bytes();
                let removed = s.clear_table(prefix);
                self.shared.adjust_used_bytes(before, s.memory_bytes());
                removed
            };
            drop(removed);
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

    #[test]
    fn row_cache_accounts_containers_and_compacts_on_shrink() {
        let mgr = rizzdb_core::MemoryManager::new(64 << 20);
        let cap = 32 << 20u64;
        let shared = Arc::new(RowCache::new(
            cap,
            mgr.slot(rizzdb_core::MemoryClass::Cache),
        ));
        let table = RowCache::for_table(&shared, 42);
        let wgen = AtomicU64::new(0);
        let total = 30_000u64;
        for i in 0..total {
            let k = i.to_be_bytes();
            let row = Row::new(vec![Value::Int64(i as i64)]);
            table.insert_if_clean(
                &k,
                Timestamp::new(1),
                Timestamp::new(1),
                RowId::new(i + 1),
                row,
                &wgen,
                0,
            );
        }
        // `used_bytes()` must equal the exact sum of payload + container_heap_bytes across shards.
        let shard_sum: u64 = shared.shards.iter().map(|s| s.lock().memory_bytes()).sum();
        assert_eq!(shared.used_bytes(), shard_sum);
        assert_eq!(mgr.used(rizzdb_core::MemoryClass::Cache), shard_sum);
        let payload_sum: u64 = shared.shards.iter().map(|s| s.lock().lru.bytes()).sum();
        assert!(
            shard_sum > payload_sum,
            "RowCache must include LruIndex container_heap_bytes (total={shard_sum}, payload={payload_sum})"
        );

        // Shrinking from 32 MiB down to 64 KiB must reclaim sparse arenas and retain hot rows.
        let shrunk = 64 * 1024u64;
        shared.set_effective_capacity(shrunk);
        let after_sum: u64 = shared.shards.iter().map(|s| s.lock().memory_bytes()).sum();
        assert_eq!(shared.used_bytes(), after_sum);
        assert_eq!(mgr.used(rizzdb_core::MemoryClass::Cache), after_sum);
        assert!(after_sum <= shrunk, "after={after_sum} > shrunk={shrunk}");
        assert!(
            table.len() > 50,
            "compaction must preserve hot rows instead of flushing to 0 (len={})",
            table.len()
        );
        // Most recent key must still hit.
        assert!(
            table
                .get(&(total - 1).to_be_bytes(), Timestamp::new(1))
                .is_some()
        );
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
