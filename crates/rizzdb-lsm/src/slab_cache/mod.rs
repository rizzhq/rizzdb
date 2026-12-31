//! Shared intrusive O(1) LRU index ([`LruIndex`]) and production 128 KiB physical-slab
//! [`SizeClassSlabCache`] (`ADR-0122`).
//!
//! - [`LruIndex`] (`lru.rs`) is the single shared sharded-LRU building block backing both
//!   [`crate::BlockCache`] and `rizzdb_store::lsm::RowCache`, guaranteeing unlock-before-free.
//! - [`SizeClassSlabCache`] stores variable-length raw payloads (blocks, chunks, metadata, `.seg`
//!   blocks, encoded rows) in `MemoryArbitrator`'s 128 KiB physical [`rizzdb_core::Slab`]s
//!   partitioned into 5 bitmapped power-of-two size classes (`4K/8K/16K/32K/64K`, via
//!   Kani-verified [`rizzdb_core::SlabSlotBitmap`]) plus a bounded `Large` tier (`Arc<[u8]>`).

mod lru;
mod shard;

pub use lru::LruIndex;

use std::ops::Deref;
use std::sync::Arc;

use rizzdb_core::{
    MemoryArbitrator, NUM_SIZE_CLASSES, SIZE_CLASS_BYTES, Slab, SlabSlice, size_class_for,
};
use rizzdb_log::files::FileId;

use crate::memtable::sync::{AtomicU64, Mutex, Ordering, lock};

use shard::{DeferredDrops, EntryId, ShardCounters, ShardInsertOutcome, SlabShard};

/// Default maximum shard count for [`SizeClassSlabCache`].
pub const DEFAULT_SLAB_CACHE_SHARDS: usize = 32;

/// Cache key scoping a payload to a namespace (file ID or table ID), offset/hash, and part index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SlabCacheKey {
    /// Owning namespace (e.g. `FileId::get()` for runs/segments or `table_id as u64` for rows).
    pub namespace: u64,
    /// Byte offset or primary-key hash within `namespace`.
    pub offset: u64,
    /// Sub-entry discriminant (`0` for data blocks, `1 + col` for column chunks, etc.).
    pub part: u32,
}

impl SlabCacheKey {
    /// Builds a key scoped to a storage file (`FileId`), byte offset, and part index.
    #[inline]
    #[must_use]
    pub const fn for_file(file: FileId, offset: u64, part: u32) -> Self {
        Self {
            namespace: file.get(),
            offset,
            part,
        }
    }

    /// Builds a key scoped to a table ID and 64-bit key digest.
    #[inline]
    #[must_use]
    pub const fn for_table(table_id: u32, key_hash: u64, part: u32) -> Self {
        Self {
            namespace: table_id as u64,
            offset: key_hash,
            part,
        }
    }
}

/// Tag classifying the kind of raw payload stored in [`SizeClassSlabCache`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SlabEntryTag {
    /// Encoded LSM data block.
    DataBlock = 0,
    /// Encoded format-2 column chunk.
    ColumnChunk = 1,
    /// Encoded run metadata (block index, Bloom filter, group directory).
    RunMeta = 2,
    /// Derived-index `.seg` block payload.
    SegmentBlock = 3,
    /// Encoded row-cache payload.
    RowEntry = 4,
}

/// Reason a [`SizeClassSlabCache::insert`] skipped caching an entry (non-fatal; caller keeps its
/// own buffer).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlabInsertSkip {
    /// Payload length was `0`.
    EmptyPayload,
    /// Payload exceeded the shard's capacity (or the bounded `Large` tier cap).
    TooLargeForShard,
    /// Shard budget is full (e.g., all resident slabs are currently pinned by readers).
    BudgetFull,
    /// Cache metadata accounting could not be admitted within `MemoryArbitrator`.
    MetadataFull,
}

/// Point-in-time counters and resident byte breakdown of a [`SizeClassSlabCache`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SizeClassSlabStats {
    /// Successful lookups (`get_pinned` / `get_with`).
    pub hits: u64,
    /// Missed lookups.
    pub misses: u64,
    /// Successful inserts.
    pub inserts: u64,
    /// Entries evicted for capacity or phase-shift rebalancing.
    pub evictions: u64,
    /// Entries skipped during eviction scans because they were actively pinned.
    pub pinned_skips: u64,
    /// Physical slabs reformatted across size classes in place (zero OS allocs).
    pub slab_reformats: u64,
    /// Physical slabs returned to `MemoryArbitrator`.
    pub slabs_returned: u64,
    /// Live indexed entries across all shards.
    pub entries_count: u64,
    /// Sum of exact payload bytes across all live entries.
    pub live_payload_bytes: u64,
    /// Physical slab bytes held (`live_slabs * slab_bytes`).
    pub data_slab_bytes: u64,
    /// Accounted shard metadata bytes (`HashMap` + entry/slab tables).
    pub meta_bytes: u64,
    /// Live bytes held in the bounded `Large` overflow tier.
    pub large_bytes: u64,
    /// Total resident bytes (`data_slab_bytes + meta_bytes + large_bytes`).
    pub resident_bytes: u64,
}

#[inline]
const fn mix_slab_key(key: SlabCacheKey) -> u64 {
    let mut h = key.namespace.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    h ^= key.offset.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= (key.part as u64).wrapping_mul(0xd6e8_feb8_6659_fd93);
    h ^= h >> 30;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

fn try_alloc_large_payload(payload: &[u8]) -> Result<Arc<Box<[u8]>>, SlabInsertSkip> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(payload.len())
        .map_err(|_| SlabInsertSkip::MetadataFull)?;
    buf.extend_from_slice(payload);
    // Verify 64-byte allocator headroom before creating the 40-byte `ArcInner<Box<[u8]>>`
    // control block so hard-cap OOM tests return `Err(MetadataFull)` instead of aborting.
    let mut canary = Vec::<u8>::new();
    canary
        .try_reserve_exact(64)
        .map_err(|_| SlabInsertSkip::MetadataFull)?;
    drop(canary);
    Ok(Arc::new(buf.into_boxed_slice()))
}

/// Chooses the largest power-of-two shard count in `1..=DEFAULT_SLAB_CACHE_SHARDS` such that each
/// shard can hold at least all [`NUM_SIZE_CLASSES`] (5) size classes simultaneously under
/// `arb.idle_cache_ceiling()`, preventing cross-class slab thrashing on small memory budgets.
fn default_shards_for_arbitrator(arb: &MemoryArbitrator) -> usize {
    let ceiling = arb.idle_cache_ceiling();
    if ceiling == u64::MAX {
        return DEFAULT_SLAB_CACHE_SHARDS;
    }
    let min_per_shard = (arb.slab_bytes() as u64).saturating_mul(NUM_SIZE_CLASSES as u64);
    let max_shards = (ceiling / min_per_shard.max(1)) as usize;
    let mut shards = 1usize;
    while shards * 2 <= DEFAULT_SLAB_CACHE_SHARDS && shards * 2 <= max_shards {
        shards *= 2;
    }
    shards
}

pub(super) enum SlabPinBacking {
    Slab(SlabSlice),
    Large(Arc<Box<[u8]>>),
}

struct SlabCacheInner {
    arb: Arc<MemoryArbitrator>,
    shards: Box<[Mutex<SlabShard>]>,
    counters: Box<[ShardCounters]>,
    /// Explicit per-cache byte ceiling (`u64::MAX` delegates directly to `arb`).
    effective_capacity: AtomicU64,
}

impl SlabCacheInner {
    #[inline]
    fn shard_cap(&self) -> u64 {
        let num_shards = self.shards.len();
        let eff = self.effective_capacity.load(Ordering::Acquire);
        if eff == 0 {
            return 0;
        }
        let arb_total = self.arb.available_cache_target_bytes();
        if arb_total == 0 {
            return 0;
        }
        let arb_shard = if arb_total == u64::MAX {
            u64::MAX
        } else {
            (arb_total / num_shards as u64).max(1)
        };
        if eff == u64::MAX {
            return arb_shard;
        }
        let eff_shard = (eff / num_shards as u64).max(1);
        eff_shard.min(arb_shard)
    }

    #[inline]
    fn resident_bytes_approx(&self) -> u64 {
        self.counters.iter().fold(0u64, |acc, c| {
            acc.saturating_add(c.resident_bytes.load(Ordering::Relaxed))
        })
    }
}

/// Owned zero-copy reader pin into a [`SizeClassSlabCache`] entry (`ADR-0122`).
///
/// Dereferences directly to `&[u8]` outside any shard lock. Dropping a [`SlabPin`] releases the
/// underlying `Arc<Slab>` / `Arc<Box<[u8]>>` **before** re-locking the shard to decrement
/// `pin_count` and free any pending `evict_on_unpin` entry outside the lock.
#[must_use]
pub struct SlabPin {
    inner: Arc<SlabCacheInner>,
    shard_idx: usize,
    entry_id: EntryId,
    tag: SlabEntryTag,
    backing: Option<SlabPinBacking>,
}

impl SlabPin {
    /// Entry payload tag.
    #[inline]
    #[must_use]
    pub fn tag(&self) -> SlabEntryTag {
        self.tag
    }

    /// Borrows the pinned payload bytes with zero copy outside the shard lock.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        match self.backing.as_ref().expect("live SlabPin") {
            SlabPinBacking::Slab(s) => s.as_slice(),
            SlabPinBacking::Large(b) => b.as_ref(),
        }
    }
}

impl Deref for SlabPin {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl AsRef<[u8]> for SlabPin {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl std::fmt::Debug for SlabPin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlabPin")
            .field("tag", &self.tag)
            .field("len", &self.as_slice().len())
            .finish()
    }
}

impl Drop for SlabPin {
    fn drop(&mut self) {
        // Drop the `Arc<Slab>` / `Arc<[u8]>` FIRST (outside the shard lock) so `Arc::strong_count`
        // returns to 1 before `pin_count` drops to 0.
        drop(self.backing.take());
        let mut drops = DeferredDrops::default();
        {
            let mut g = lock(&self.inner.shards[self.shard_idx]);
            let cap = self.inner.shard_cap();
            g.unpin_entry(
                self.entry_id,
                cap,
                &self.inner.counters[self.shard_idx],
                &mut drops,
            );
            self.inner.counters[self.shard_idx]
                .resident_bytes
                .store(g.resident_bytes(), Ordering::Relaxed);
        }
        drops.finish(&self.inner.arb);
    }
}

/// Sharded physical-slab byte cache backed by [`MemoryArbitrator`] (`ADR-0122`).
#[derive(Clone)]
pub struct SizeClassSlabCache {
    inner: Arc<SlabCacheInner>,
}

impl std::fmt::Debug for SizeClassSlabCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SizeClassSlabCache")
            .field("shards", &self.inner.shards.len())
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl SizeClassSlabCache {
    /// Creates a [`SizeClassSlabCache`] backed by `arb` with an automatically sized shard count
    /// (`1..=16`, ensuring each shard can hold all 5 size classes simultaneously).
    #[must_use]
    pub fn new(arb: Arc<MemoryArbitrator>) -> Self {
        let shards = default_shards_for_arbitrator(&arb);
        Self::with_shards(arb, shards)
    }

    /// Creates a [`SizeClassSlabCache`] with `num_shards` shards (power of two `>= 1`).
    ///
    /// # Panics
    ///
    /// Panics if `num_shards == 0` or is not a power of two.
    #[must_use]
    pub fn with_shards(arb: Arc<MemoryArbitrator>, num_shards: usize) -> Self {
        assert!(
            num_shards >= 1 && num_shards.is_power_of_two(),
            "num_shards must be a power of two >= 1"
        );
        let shards: Box<[Mutex<SlabShard>]> = (0..num_shards)
            .map(|_| {
                // lock: leaf (sharded SizeClassSlabCache)
                Mutex::new(SlabShard::new(Arc::clone(&arb)))
            })
            .collect();
        let counters: Box<[ShardCounters]> =
            (0..num_shards).map(|_| ShardCounters::default()).collect();
        Self {
            inner: Arc::new(SlabCacheInner {
                arb,
                shards,
                counters,
                effective_capacity: AtomicU64::new(u64::MAX),
            }),
        }
    }

    /// Underlying [`MemoryArbitrator`].
    #[inline]
    #[must_use]
    pub fn arbitrator(&self) -> &Arc<MemoryArbitrator> {
        &self.inner.arb
    }

    /// Shard index for `key`.
    #[inline]
    #[must_use]
    pub fn shard_idx(&self, key: SlabCacheKey) -> usize {
        #[allow(clippy::cast_possible_truncation)]
        {
            (mix_slab_key(key) as usize) & (self.inner.shards.len() - 1)
        }
    }

    /// Inserts `payload` under `(key, tag)`. All evicted `Large` buffers, retired metadata tables,
    /// and returned physical slabs are dropped/returned **outside** the shard mutex (`ADR-0122`).
    pub fn insert(
        &self,
        key: SlabCacheKey,
        tag: SlabEntryTag,
        payload: &[u8],
    ) -> Result<(), SlabInsertSkip> {
        let _pause = rizzdb_core::QueryAllocScope::pause();
        if payload.is_empty() {
            return Err(SlabInsertSkip::EmptyPayload);
        }
        let max_inline =
            (self.inner.arb.slab_bytes() / 2).min(SIZE_CLASS_BYTES[NUM_SIZE_CLASSES - 1]);
        let fast_cap = self.inner.shard_cap();
        if (payload.len() as u64) > fast_cap {
            return Err(SlabInsertSkip::TooLargeForShard);
        }
        // Fallibly allocate `Large` overflow buffer OUTSIDE the shard lock when needed; kept in
        // `&mut Option` so any error exit still drops it outside the shard lock.
        let mut large_payload = if size_class_for(payload.len(), max_inline).is_none() {
            let slab_sz = self.inner.arb.slab_bytes() as u64;
            let large_cap = SlabShard::large_tier_cap(fast_cap, slab_sz);
            if (payload.len() as u64) > large_cap {
                return Err(SlabInsertSkip::TooLargeForShard);
            }
            Some(try_alloc_large_payload(payload)?)
        } else {
            None
        };

        let idx = self.shard_idx(key);
        let mut fresh_slab: Option<Slab> = None;
        let mut claim_failed = false;
        let mut final_res = Err(SlabInsertSkip::BudgetFull);
        for _ in 0..4 {
            let mut drops = DeferredDrops::default();
            let outcome = {
                let mut g = lock(&self.inner.shards[idx]);
                // Re-read shard_cap under the shard lock to eliminate TOCTOU with set_effective_capacity.
                let shard_cap = self.inner.shard_cap();
                let res = g.insert(
                    key,
                    tag,
                    payload,
                    &mut large_payload,
                    &mut fresh_slab,
                    claim_failed,
                    shard_cap,
                    &self.inner.counters[idx],
                    &mut drops,
                );
                self.inner.counters[idx]
                    .resident_bytes
                    .store(g.resident_bytes(), Ordering::Relaxed);
                res
            };
            let had_slabs = drops.has_slabs();
            drops.finish(&self.inner.arb);
            match outcome {
                ShardInsertOutcome::Ok => {
                    final_res = Ok(());
                    break;
                }
                ShardInsertOutcome::NeedFreshSlab => match self.inner.arb.try_claim_cache_slab() {
                    Ok(raw) => fresh_slab = Some(raw),
                    Err(_) => claim_failed = true,
                },
                ShardInsertOutcome::Skip(
                    SlabInsertSkip::BudgetFull | SlabInsertSkip::MetadataFull,
                ) if had_slabs => {
                    // Retry now that `drops.finish` credited evicted slabs outside the shard lock.
                }
                ShardInsertOutcome::Skip(skip) => {
                    final_res = Err(skip);
                    break;
                }
            }
        }
        if let Some(unused) = fresh_slab {
            self.inner.arb.return_cache_slab(unused);
        }
        drop(large_payload);
        final_res
    }

    /// Looks up `key`, promotes it to MRU, and passes `(tag, &[u8])` to `f` under the shard lock
    /// (for tiny O(1) reads/copies). Prefer [`Self::get_pinned`] when callers hold the bytes across
    /// non-trivial decoding work.
    pub fn get_with<R>(
        &self,
        key: SlabCacheKey,
        f: impl FnOnce(SlabEntryTag, &[u8]) -> R,
    ) -> Option<R> {
        let idx = self.shard_idx(key);
        let mut g = lock(&self.inner.shards[idx]);
        g.get_with(key, &self.inner.counters[idx], f)
    }

    /// Looks up `key`, promotes it to MRU, and returns an owned zero-copy [`SlabPin`] readable
    /// outside the shard lock (`ADR-0122`).
    pub fn get_pinned(&self, key: SlabCacheKey) -> Option<SlabPin> {
        let idx = self.shard_idx(key);
        let (entry_id, tag, backing) = {
            let mut g = lock(&self.inner.shards[idx]);
            g.pin_entry(key, &self.inner.counters[idx], true)?
        };
        Some(SlabPin {
            inner: Arc::clone(&self.inner),
            shard_idx: idx,
            entry_id,
            tag,
            backing: Some(backing),
        })
    }

    /// Scan-resistant lookup returning an owned zero-copy [`SlabPin`] without promoting LRU or
    /// mutating hit/miss counters.
    pub fn peek_pinned(&self, key: SlabCacheKey) -> Option<SlabPin> {
        let idx = self.shard_idx(key);
        let (entry_id, tag, backing) = {
            let mut g = lock(&self.inner.shards[idx]);
            g.pin_entry(key, &self.inner.counters[idx], false)?
        };
        Some(SlabPin {
            inner: Arc::clone(&self.inner),
            shard_idx: idx,
            entry_id,
            tag,
            backing: Some(backing),
        })
    }

    /// Removes one cached entry by exact `key` (unlock-before-free).
    pub fn remove(&self, key: SlabCacheKey) -> bool {
        let _pause = rizzdb_core::QueryAllocScope::pause();
        let idx = self.shard_idx(key);
        let mut drops = DeferredDrops::default();
        let removed = {
            let mut g = lock(&self.inner.shards[idx]);
            let r = g.remove_key(key, &mut drops);
            self.inner.counters[idx]
                .resident_bytes
                .store(g.resident_bytes(), Ordering::Relaxed);
            r
        };
        drops.finish(&self.inner.arb);
        removed
    }

    /// Evicts every entry belonging to `namespace` (e.g. a retired `FileId::get()` or dropped
    /// `table_id as u64`) across all shards, returning empty slabs to `MemoryArbitrator` outside
    /// shard locks. Any currently pinned entry is removed from the index and freed automatically
    /// when its last [`SlabPin`] drops.
    pub fn evict_namespace(&self, namespace: u64) -> u64 {
        let _pause = rizzdb_core::QueryAllocScope::pause();
        let mut total = 0u64;
        for (idx, shard) in self.inner.shards.iter().enumerate() {
            let mut drops = DeferredDrops::default();
            {
                let mut g = lock(shard);
                total += g.evict_namespace(namespace, &self.inner.counters[idx], &mut drops);
                self.inner.counters[idx]
                    .resident_bytes
                    .store(g.resident_bytes(), Ordering::Relaxed);
            }
            drops.finish(&self.inner.arb);
        }
        total
    }

    /// Evicts every entry belonging to `file` across all shards.
    pub fn evict_file(&self, file: FileId) -> u64 {
        self.evict_namespace(file.get())
    }

    /// Lock-free approximate resident byte usage across all shards.
    #[inline]
    #[must_use]
    pub fn resident_bytes_approx(&self) -> u64 {
        self.inner.resident_bytes_approx()
    }

    /// Current explicit effective byte capacity ceiling (`u64::MAX` when unbounded).
    #[inline]
    #[must_use]
    pub fn effective_capacity(&self) -> u64 {
        self.inner.effective_capacity.load(Ordering::Acquire)
    }

    /// Sets an explicit effective byte capacity ceiling (`u64::MAX` defers solely to
    /// `MemoryArbitrator`) and immediately shrinks shards when the ceiling decreases or when
    /// resident bytes exceed the current watermark.
    pub fn set_effective_capacity(&self, capacity: u64) {
        let _pause = rizzdb_core::QueryAllocScope::pause();
        let prev = self
            .inner
            .effective_capacity
            .swap(capacity, Ordering::AcqRel);
        let approx = self.resident_bytes_approx();
        if (capacity == 0 || approx > 0)
            && (capacity < prev
                || approx > capacity.min(self.inner.arb.available_cache_target_bytes()))
        {
            self.shrink_to_watermark();
        }
    }

    /// Non-blocking best-effort shrink across shards (skips shards already within target and
    /// contended shards without taking locks; unlock-before-free).
    pub fn poll_shrink(&self) {
        let _pause = rizzdb_core::QueryAllocScope::pause();
        let target = self.inner.shard_cap();
        for (idx, shard) in self.inner.shards.iter().enumerate() {
            if self.inner.counters[idx]
                .resident_bytes
                .load(Ordering::Relaxed)
                <= target
            {
                continue;
            }
            let mut drops = DeferredDrops::default();
            if let Ok(mut g) = shard.try_lock()
                && g.resident_bytes() > target
            {
                g.shrink_to_target(target, &self.inner.counters[idx], &mut drops);
                self.inner.counters[idx]
                    .resident_bytes
                    .store(g.resident_bytes(), Ordering::Relaxed);
            }
            drops.finish(&self.inner.arb);
        }
    }

    /// Blocking shrink across all shards down to the current arbitrator/effective watermark
    /// (unlock-before-free).
    pub fn shrink_to_watermark(&self) {
        let _pause = rizzdb_core::QueryAllocScope::pause();
        for (idx, shard) in self.inner.shards.iter().enumerate() {
            let mut drops = DeferredDrops::default();
            {
                let mut g = lock(shard);
                let target = self.inner.shard_cap();
                if g.resident_bytes() > target {
                    g.shrink_to_target(target, &self.inner.counters[idx], &mut drops);
                    self.inner.counters[idx]
                        .resident_bytes
                        .store(g.resident_bytes(), Ordering::Relaxed);
                }
            }
            drops.finish(&self.inner.arb);
        }
    }

    /// Snapshot of live counters and resident byte usage across all shards.
    #[must_use]
    pub fn stats(&self) -> SizeClassSlabStats {
        let mut out = SizeClassSlabStats::default();
        for (idx, shard) in self.inner.shards.iter().enumerate() {
            let g = lock(shard);
            let c = &self.inner.counters[idx];
            out.hits += c.hits.load(Ordering::Relaxed);
            out.misses += c.misses.load(Ordering::Relaxed);
            out.inserts += c.inserts.load(Ordering::Relaxed);
            out.evictions += c.evictions.load(Ordering::Relaxed);
            out.pinned_skips += c.pinned_skips.load(Ordering::Relaxed);
            out.slab_reformats += c.slab_reformats.load(Ordering::Relaxed);
            out.slabs_returned += c.slabs_returned.load(Ordering::Relaxed);
            out.entries_count += g.index.len() as u64;
            out.live_payload_bytes += g.live_payload_bytes;
            out.data_slab_bytes += g.data_slab_bytes();
            out.meta_bytes += g.charged_meta_bytes;
            out.large_bytes += g.large_bytes;
            out.resident_bytes += g.resident_bytes();
        }
        out
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use rizzdb_core::{DEFAULT_SLAB_BYTES, default_work_reserve};

    #[test]
    fn size_class_slab_cache_insert_pin_evict_and_zero_leak() {
        let budget = 8 << 20;
        let arb = MemoryArbitrator::with_release_delay(
            budget,
            DEFAULT_SLAB_BYTES,
            default_work_reserve(budget),
            0,
        );
        let cache = SizeClassSlabCache::with_shards(Arc::clone(&arb), 4);

        // Insert across all 5 size classes + Large tier.
        let sizes = [1024usize, 4096, 8192, 16384, 32768, 65536, 96 * 1024];
        for (i, &sz) in sizes.iter().enumerate() {
            let payload = vec![(i as u8).wrapping_add(1); sz];
            let k = SlabCacheKey::for_file(FileId(1), i as u64, 0);
            cache
                .insert(k, SlabEntryTag::DataBlock, &payload)
                .expect("insert fits");
            let pin = cache.get_pinned(k).expect("hit");
            assert_eq!(pin.len(), sz);
            assert_eq!(pin[0], (i as u8).wrapping_add(1));
            assert_eq!(pin[sz - 1], (i as u8).wrapping_add(1));
        }

        // Pin one entry, evict its entire file namespace while pinned, verify reader still sees
        // intact bytes and entry frees cleanly when pin drops (and repeated evict returns 0).
        let k0 = SlabCacheKey::for_file(FileId(1), 0, 0);
        let held_pin = cache.get_pinned(k0).expect("pinned hit");
        assert_eq!(cache.evict_file(FileId(1)), 7);
        assert_eq!(cache.evict_file(FileId(1)), 0);
        assert!(cache.get_pinned(k0).is_none());
        assert_eq!(held_pin.len(), 1024);
        assert_eq!(held_pin[0], 1);
        drop(held_pin);

        cache.shrink_to_watermark();
        drop(cache);
        let snap = arb.snapshot();
        assert_eq!(snap.cache_slab_bytes, 0);
        assert_eq!(snap.cache_meta_bytes, 0);
        assert_eq!(snap.cache_large_bytes, 0);
        assert_eq!(snap.total_used_bytes, 0);
    }

    #[test]
    fn size_class_slab_cache_enforces_large_cap_shrink_zero_and_metadata_reclaim() {
        let budget = 2 << 20;
        let arb = MemoryArbitrator::with_release_delay(
            budget,
            DEFAULT_SLAB_BYTES,
            default_work_reserve(budget),
            0,
        );
        let cache = SizeClassSlabCache::with_shards(Arc::clone(&arb), 2);
        // Each shard gets ~900 KiB -> Large tier capped at half (~450 KiB).
        let huge = vec![0xAAu8; 600 * 1024];
        assert_eq!(
            cache.insert(
                SlabCacheKey::for_file(FileId(9), 0, 0),
                SlabEntryTag::ColumnChunk,
                &huge
            ),
            Err(SlabInsertSkip::TooLargeForShard)
        );

        // Pin a 4K entry, then disable the cache (`set_effective_capacity(0)`): entry must become
        // un-hittable immediately and fully release slab + metadata as soon as the pin drops.
        let k = SlabCacheKey::for_file(FileId(2), 1, 0);
        cache
            .insert(k, SlabEntryTag::DataBlock, &vec![0x55u8; 4096])
            .expect("insert 4K");
        let pin = cache.get_pinned(k).expect("pinned");
        cache.set_effective_capacity(0);
        assert!(cache.get_pinned(k).is_none());
        drop(pin);
        let stats = cache.stats();
        assert_eq!(stats.entries_count, 0);
        assert_eq!(stats.data_slab_bytes, 0);
        assert_eq!(stats.meta_bytes, 0);
        assert_eq!(stats.resident_bytes, 0);

        // Small non-zero effective capacity (8 B < 128 KiB slab) clamps shard_cap >= 1 without
        // allocating a 128 KiB physical slab past shard_cap.
        cache.set_effective_capacity(8);
        assert!(cache.inner.shard_cap() >= 1);
        assert_eq!(
            cache.insert(k, SlabEntryTag::DataBlock, &[1u8]),
            Err(SlabInsertSkip::TooLargeForShard)
        );
        assert_eq!(cache.stats().data_slab_bytes, 0);
    }

    #[test]
    fn size_class_slab_cache_large_insert_retries_after_slab_eviction_at_full_budget() {
        // 512 KiB budget with 0 reserve, 1 shard: 3 physical slabs (384 KiB) fill budget;
        // inserting a 200 KiB Large entry must evict slabs, flush to arbitrator, and succeed.
        let budget = 512 * 1024;
        let arb = MemoryArbitrator::with_release_delay(budget, DEFAULT_SLAB_BYTES, 0, 0);
        let cache = SizeClassSlabCache::with_shards(Arc::clone(&arb), 1);
        for i in 0..6u64 {
            cache
                .insert(
                    SlabCacheKey::for_file(FileId(3), i, 0),
                    SlabEntryTag::DataBlock,
                    &vec![i as u8; 64 * 1024],
                )
                .expect("fill slabs");
        }
        assert!(cache.stats().data_slab_bytes >= 384 * 1024);

        let large = vec![0xEEu8; 200 * 1024];
        let lk = SlabCacheKey::for_file(FileId(3), 999, 0);
        cache
            .insert(lk, SlabEntryTag::ColumnChunk, &large)
            .expect("Large insert succeeds after flushing evicted slabs to arbitrator");
        let pin = cache.get_pinned(lk).expect("Large hit");
        assert_eq!(pin.len(), large.len());
        drop(pin);
        drop(cache);
        assert_eq!(arb.snapshot().total_used_bytes, 0);
    }

    #[test]
    fn lru_index_returns_evicted_and_removed_values_for_unlock_before_free() {
        let mut lru: LruIndex<u64, String> = LruIndex::new();
        assert!(lru.insert(1, "a".to_owned(), 100).is_none());
        assert!(lru.insert(2, "b".to_owned(), 100).is_none());
        assert!(lru.insert(3, "c".to_owned(), 100).is_none());
        assert_eq!(lru.bytes(), 300);

        let evicted = lru.evict_to(150);
        assert_eq!(evicted.len(), 2);
        assert_eq!(evicted[0].0, "a");
        assert_eq!(evicted[1].0, "b");
        assert_eq!(lru.bytes(), 100);

        let removed = lru.remove_where(|&k| k == 3);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].0, "c");
        assert_eq!(lru.bytes(), 0);
        assert!(lru.is_empty());
    }

    #[test]
    fn slab_shard_insert_survives_empty_metadata_reset_without_oob_panic() {
        // Exact reproducer for the empty-metadata reset sequence:
        // 1. Populate 32 inline entries in a 1-shard cache so `entries.capacity() >= 32` and
        //    `charged_meta_bytes > 2 KiB`, plus one 160 KiB `Large` entry.
        // 2. Remove all 32 inline entries and shrink to 200 KiB (`160 KiB < 200 KiB < 288 KiB`) so
        //    the empty 128 KiB inline slab is returned (`live_slabs == 0`) while the `Large` entry
        //    and the >=32-slot `entries`/`index` metadata remain resident.
        // 3. Apply pressure dynamically so `available_cache_target_bytes == 130 KiB` WITHOUT
        //    pre-shrinking the shard; an inline insert then enters `SlabShard::insert` with
        //    `shard_cap = 130 KiB`, runs `shrink_to_target(2 KiB)` -> evicts the last `Large`
        //    entry -> triggers `reset_empty_metadata` (wiping `entries` to `len == 0`), claims a
        //    fresh slab, re-reserves metadata post-eviction, and commits cleanly without panic.
        let budget = 512 * 1024;
        let arb = MemoryArbitrator::with_release_delay(budget, DEFAULT_SLAB_BYTES, 0, 0);
        let cache = SizeClassSlabCache::with_shards(Arc::clone(&arb), 1);

        for i in 0..32u64 {
            let k = SlabCacheKey::for_file(FileId(8), i, 0);
            cache
                .insert(k, SlabEntryTag::DataBlock, &[0xCCu8; 1024])
                .expect("grow meta");
        }
        let large_key = SlabCacheKey::for_file(FileId(7), 100, 0);
        let large_payload = vec![0xBBu8; 160 * 1024];
        cache
            .insert(large_key, SlabEntryTag::ColumnChunk, &large_payload)
            .expect("insert Large entry");
        for i in 0..32u64 {
            assert!(cache.remove(SlabCacheKey::for_file(FileId(8), i, 0)));
        }
        // `200 KiB` forces the empty 128 KiB slab out (`128K + 160K > 200K`) while keeping the
        // 160 KiB Large entry and grown metadata tables resident (`live_slabs == 0`).
        cache.set_effective_capacity(200 * 1024);
        assert_eq!(cache.stats().data_slab_bytes, 0);
        assert_eq!(cache.stats().entries_count, 1);
        assert!(
            cache.stats().meta_bytes > 2048,
            "expected meta_bytes > 2 KiB, got {}",
            cache.stats().meta_bytes
        );
        // Relax explicit ceiling so `shard_cap()` inside `insert` is driven by the dynamic
        // arbitrator pressure below rather than a pre-insert `shrink_to_watermark`.
        cache.set_effective_capacity(u64::MAX);

        let pressure = arb.reserve_pressure((512 - 130) * 1024);
        let trigger_key = SlabCacheKey::for_file(FileId(9), 1, 0);
        cache
            .insert(trigger_key, SlabEntryTag::DataBlock, &[0xDDu8; 2048])
            .expect("insert after in-flight reset_empty_metadata must succeed without panic");
        let pin = cache.get_pinned(trigger_key).expect("hit inserted key");
        assert_eq!(pin.len(), 2048);
        assert_eq!(pin[0], 0xDD);
        drop(pin);
        drop(pressure);
        drop(cache);
        assert_eq!(arb.snapshot().total_used_bytes, 0);
    }

    #[test]
    fn block_cache_coordinates_lru_and_slab_tiers_under_shared_budget() {
        // Exercises `< 2 MiB` BlockCache (`max_cache ~= 1.8 MiB`), verifying automatic power-of-two
        // slab shard clamping, pinned `SlabPin` + `LruIndex` budget bounding, and capacity recovery
        // after `evict_all_of_file`.
        let budget = 2 << 20;
        let mgr = rizzdb_core::MemoryManager::new(budget);
        let max_cache = mgr.dynamic_cache_ceiling();
        let cache = crate::BlockCache::new(max_cache, mgr.slot(rizzdb_core::MemoryClass::Cache));

        for i in 0..40u64 {
            let _ = cache.insert_raw(
                FileId(11),
                i * 16384,
                0,
                SlabEntryTag::DataBlock,
                &[0x33u8; 16384],
            );
        }
        assert!(cache.slab_cache().stats().resident_bytes > 0);
        assert!(mgr.used(rizzdb_core::MemoryClass::Cache) <= max_cache);

        // Hold an active `SlabPin` while inserting `LruIndex` entries: combined `MemoryClass::Cache`
        // (`LruIndex + SizeClassSlabCache`) must never exceed `max_cache` or `budget`.
        let held_pin = cache.get_raw(FileId(11), 0, 0).expect("pinned slab entry");
        for i in 0..40u64 {
            cache.insert_custom(FileId(12), i, 1, Arc::new([0u8; 16384]), 16384);
        }
        assert!(mgr.used(rizzdb_core::MemoryClass::Cache) <= max_cache);
        assert!(mgr.total_used() <= budget);
        drop(held_pin);

        cache.evict_all_of_file(FileId(12));
        for i in 40..60u64 {
            let _ = cache.insert_raw(
                FileId(13),
                i * 16384,
                0,
                SlabEntryTag::DataBlock,
                &[0x44u8; 16384],
            );
        }
        assert!(mgr.used(rizzdb_core::MemoryClass::Cache) <= max_cache);

        cache.set_effective_capacity(0);
        assert_eq!(cache.used_bytes(), 0);
        assert_eq!(cache.slab_cache().stats().resident_bytes, 0);
        assert_eq!(mgr.used(rizzdb_core::MemoryClass::Cache), 0);
        assert_eq!(mgr.total_used(), 0);
    }
}
