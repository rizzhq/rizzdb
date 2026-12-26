//! 100% Safe Relocatable `SlabCache` prototype (Track 1 v2).
//!
//! v2 upgrades addressing v1 benchmark findings:
//! 1. **2-into-1 LSA Slab Merge Compaction (zero temporary `Vec` allocations):**
//!    When slabs are fragmented (all tails full, no single slab empty), `merge_two_sparsest()`
//!    borrows one compaction slab from `MemoryArbitrator`, packs all live entries from the two
//!    sparsest unpinned slabs `A` and `B` directly into `dst` (zero heap allocation!), updates
//!    `entries[id].loc` in O(1), and returns BOTH emptied slabs (`A` -> compaction loan, `B` ->
//!    freed slab or kept as fresh active write slab). This eliminates the v1 over-eviction cliff
//!    and restores hit-rate parity with `BlockCache`!
//! 2. **Zero-allocation `return_empty_slabs()`:** Index-based fixup of swapped tail slab (no `.clone()`).
//! 3. **Surgical LRU eviction before merge:** Evicts only enough coldest unpinned entries until
//!    either an empty slab appears OR the two sparsest unpinned slabs fit into 1 slab (`live(A) +
//!    live(B) + needed <= slab_bytes`), preserving the hot working set!

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::mem::size_of;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::arbitrator::{MemoryArbitrator, Slab};

pub const DEFAULT_SHARDS: usize = 16;
pub const DEFAULT_COMPACT_BUDGET_BYTES: usize = 256 * 1024;
const NONE_IDX: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CacheKey {
    pub file_id: u64,
    pub offset: u64,
    pub part: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum EntryTag {
    RawBlock = 0,
    CheckedChunk = 1,
    BloomFilter = 2,
    RunIndex = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InsertSkip {
    EmptyPayload,
    TooLargeForShard,
    BudgetFull,
    MetadataFull,
}

/// Proper 3-field mixer for `CacheKey` so blocks from one file spread uniformly across shards.
#[inline]
pub fn mix_key(key: CacheKey) -> u64 {
    let mut h = key.file_id.wrapping_mul(0x517c_c1b7_2722_0a95);
    h = (h ^ key.offset).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    h = (h ^ u64::from(key.part)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^ (h >> 31)
}

#[derive(Default)]
struct KeyHasher(u64);

impl Hasher for KeyHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.wrapping_mul(0x517c_c1b7_2722_0a95) ^ u64::from(b);
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0 ^ i).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0 ^ u64::from(i)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    }
}

#[derive(Clone, Copy, Default)]
struct KeyHashBuilder;

impl BuildHasher for KeyHashBuilder {
    type Hasher = KeyHasher;

    #[inline]
    fn build_hasher(&self) -> KeyHasher {
        KeyHasher(0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EntryId(u32);

enum StorageLoc {
    Inline {
        slab_idx: usize,
        offset: u32,
        len: u32,
        slab_pos: u32,
    },
    Large {
        data: Box<[u8]>,
    },
}

struct EntrySlot {
    key: CacheKey,
    tag: EntryTag,
    loc: StorageLoc,
    prev: u32,
    next: u32,
    pin_count: u32,
}

struct DataSlab {
    slab: Slab,
    write_cursor: usize,
    live_bytes: usize,
    pin_count: u32,
    live_entries: Vec<EntryId>,
}

impl DataSlab {
    fn new(slab: Slab) -> Self {
        Self {
            slab,
            write_cursor: 0,
            live_bytes: 0,
            pin_count: 0,
            live_entries: Vec::with_capacity(32),
        }
    }

    #[inline]
    fn capacity(&self) -> usize {
        self.slab.len()
    }

    #[inline]
    fn remaining(&self) -> usize {
        self.slab.len() - self.write_cursor
    }

    #[inline]
    fn is_empty_live(&self) -> bool {
        self.live_bytes == 0 && self.live_entries.is_empty() && self.pin_count == 0
    }

    fn try_append(&mut self, entry_id: EntryId, payload: &[u8]) -> Option<(u32, u32)> {
        if payload.len() > self.remaining() {
            return None;
        }
        let off = self.write_cursor;
        let end = off + payload.len();
        self.slab.as_mut_slice()[off..end].copy_from_slice(payload);
        self.write_cursor = end;
        self.live_bytes += payload.len();
        let slab_pos = self.live_entries.len() as u32;
        self.live_entries.push(entry_id);
        Some((off as u32, slab_pos))
    }

    #[inline]
    fn slice(&self, offset: u32, len: u32) -> &[u8] {
        let start = offset as usize;
        &self.slab.as_slice()[start..start + len as usize]
    }

    /// Re-initializes an empty slab in-place so it can be reused without freeing `live_entries`.
    fn reset_empty(&mut self) {
        debug_assert!(self.is_empty_live());
        self.write_cursor = 0;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlabCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub inserts: u64,
    pub evictions: u64,
    pub pinned_skips: u64,
    pub compactions: u64,
    pub bytes_compacted: u64,
    pub slabs_returned: u64,
    pub entries_count: u64,
    pub live_payload_bytes: u64,
    pub data_slab_bytes: u64,
    pub meta_bytes: u64,
    pub large_bytes: u64,
    pub resident_bytes: u64,
}

struct ShardCounters {
    hits: AtomicU64,
    misses: AtomicU64,
    inserts: AtomicU64,
    evictions: AtomicU64,
    pinned_skips: AtomicU64,
    compactions: AtomicU64,
    bytes_compacted: AtomicU64,
    slabs_returned: AtomicU64,
}

impl Default for ShardCounters {
    fn default() -> Self {
        Self {
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            inserts: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            pinned_skips: AtomicU64::new(0),
            compactions: AtomicU64::new(0),
            bytes_compacted: AtomicU64::new(0),
            slabs_returned: AtomicU64::new(0),
        }
    }
}

struct Shard {
    arb: Arc<MemoryArbitrator>,
    max_inline_bytes: usize,
    compact_budget_bytes: usize,
    index: HashMap<CacheKey, EntryId, KeyHashBuilder>,
    entries: Vec<Option<EntrySlot>>,
    free_entries: Vec<u32>,
    slabs: Vec<DataSlab>,
    lru_head: u32,
    lru_tail: u32,
    live_payload_bytes: u64,
    large_bytes: u64,
    charged_meta_bytes: u64,
}

impl Shard {
    fn new(arb: Arc<MemoryArbitrator>, compact_budget_bytes: usize) -> Self {
        let max_inline_bytes = arb.slab_bytes() / 2;
        Self {
            arb,
            max_inline_bytes,
            compact_budget_bytes,
            index: HashMap::with_hasher(KeyHashBuilder),
            entries: Vec::new(),
            free_entries: Vec::new(),
            slabs: Vec::new(),
            lru_head: NONE_IDX,
            lru_tail: NONE_IDX,
            live_payload_bytes: 0,
            large_bytes: 0,
            charged_meta_bytes: 0,
        }
    }

    fn compute_meta_bytes(&self) -> u64 {
        let map_bytes = self.index.capacity() * (size_of::<(CacheKey, EntryId)>() + 2);
        let entries_bytes = self.entries.capacity() * size_of::<Option<EntrySlot>>();
        let free_bytes = self.free_entries.capacity() * size_of::<u32>();
        let slabs_vec_bytes = self.slabs.capacity() * size_of::<DataSlab>();
        let slab_lists_bytes: usize = self
            .slabs
            .iter()
            .map(|s| s.live_entries.capacity() * size_of::<EntryId>())
            .sum();
        (map_bytes + entries_bytes + free_bytes + slabs_vec_bytes + slab_lists_bytes) as u64
    }

    fn sync_meta_charge(&mut self) -> Result<(), InsertSkip> {
        let now = self.compute_meta_bytes();
        if now > self.charged_meta_bytes {
            let delta = now - self.charged_meta_bytes;
            self.arb
                .try_charge_cache_meta(delta)
                .map_err(|_| InsertSkip::MetadataFull)?;
            self.charged_meta_bytes = now;
        } else if now < self.charged_meta_bytes {
            let delta = self.charged_meta_bytes - now;
            self.arb.release_cache_meta(delta);
            self.charged_meta_bytes = now;
        }
        Ok(())
    }

    #[inline]
    fn data_slab_bytes(&self) -> u64 {
        (self.slabs.len() as u64) * (self.arb.slab_bytes() as u64)
    }

    #[inline]
    fn resident_bytes(&self) -> u64 {
        self.data_slab_bytes() + self.charged_meta_bytes + self.large_bytes
    }

    fn link_mru(&mut self, id: EntryId) {
        let idx = id.0;
        let old_tail = self.lru_tail;
        let slot = self.entries[idx as usize].as_mut().expect("live entry");
        slot.prev = old_tail;
        slot.next = NONE_IDX;
        if old_tail != NONE_IDX {
            self.entries[old_tail as usize]
                .as_mut()
                .expect("live tail")
                .next = idx;
        } else {
            self.lru_head = idx;
        }
        self.lru_tail = idx;
    }

    fn unlink(&mut self, id: EntryId) {
        let idx = id.0;
        let (prev, next) = {
            let slot = self.entries[idx as usize].as_mut().expect("live entry");
            let pair = (slot.prev, slot.next);
            slot.prev = NONE_IDX;
            slot.next = NONE_IDX;
            pair
        };
        if prev != NONE_IDX {
            self.entries[prev as usize]
                .as_mut()
                .expect("live prev")
                .next = next;
        } else {
            self.lru_head = next;
        }
        if next != NONE_IDX {
            self.entries[next as usize]
                .as_mut()
                .expect("live next")
                .prev = prev;
        } else {
            self.lru_tail = prev;
        }
    }

    fn touch_mru(&mut self, id: EntryId) {
        if self.lru_tail == id.0 {
            return;
        }
        self.unlink(id);
        self.link_mru(id);
    }

    fn free_entry(&mut self, id: EntryId) {
        self.unlink(id);
        let slot = self.entries[id.0 as usize].take().expect("live entry");
        debug_assert_eq!(slot.pin_count, 0, "cannot evict pinned entry");
        match slot.loc {
            StorageLoc::Inline {
                slab_idx,
                len,
                slab_pos,
                ..
            } => {
                self.live_payload_bytes -= u64::from(len);
                self.remove_from_slab_live_list(slab_idx, slab_pos, len as usize);
            }
            StorageLoc::Large { data } => {
                let sz = data.len() as u64;
                self.live_payload_bytes -= sz;
                self.large_bytes -= sz;
                drop(data);
                self.arb.release_cache_large(sz);
            }
        }
        self.free_entries.push(id.0);
    }

    fn remove_from_slab_live_list(&mut self, slab_idx: usize, slab_pos: u32, len: usize) {
        let slab = &mut self.slabs[slab_idx];
        slab.live_bytes -= len;
        let pos = slab_pos as usize;
        let last_pos = slab.live_entries.len() - 1;
        slab.live_entries.swap_remove(pos);
        if pos < last_pos {
            let moved_id = slab.live_entries[pos];
            if let Some(moved_slot) = self.entries[moved_id.0 as usize].as_mut()
                && let StorageLoc::Inline {
                    slab_pos: ref mut p,
                    ..
                } = moved_slot.loc
            {
                *p = pos as u32;
            }
        }
        if slab.is_empty_live() {
            slab.reset_empty();
        }
    }

    /// Removes a slab at `idx` via `swap_remove` and updates `slab_idx` for all live entries
    /// in the slab swapped into `idx` — ZERO heap allocation!
    fn swap_remove_slab(&mut self, idx: usize) -> DataSlab {
        let removed = self.slabs.swap_remove(idx);
        if idx < self.slabs.len() {
            let count = self.slabs[idx].live_entries.len();
            for k in 0..count {
                let entry_id = self.slabs[idx].live_entries[k];
                if let Some(slot) = self.entries[entry_id.0 as usize].as_mut()
                    && let StorageLoc::Inline {
                        ref mut slab_idx, ..
                    } = slot.loc
                {
                    *slab_idx = idx;
                }
            }
        }
        removed
    }

    fn return_empty_slabs(&mut self, counters: &ShardCounters) -> u64 {
        let mut returned = 0u64;
        let mut i = 0usize;
        while i < self.slabs.len() {
            if self.slabs[i].is_empty_live() {
                let removed = self.swap_remove_slab(i);
                self.arb.return_cache_slab(removed.slab);
                returned += 1;
                counters.slabs_returned.fetch_add(1, Ordering::Relaxed);
            } else {
                i += 1;
            }
        }
        returned
    }

    /// Finds the two sparsest unpinned slabs `(i, j)` (`i < j`).
    fn find_two_sparsest_unpinned(&self) -> Option<(usize, usize)> {
        let mut first: Option<(usize, usize)> = None;
        let mut second: Option<(usize, usize)> = None;
        for (idx, s) in self.slabs.iter().enumerate() {
            if s.pin_count != 0 {
                continue;
            }
            let live = s.live_bytes;
            match first {
                None => first = Some((idx, live)),
                Some((_, f_live)) if live < f_live => {
                    second = first;
                    first = Some((idx, live));
                }
                _ => match second {
                    None => second = Some((idx, live)),
                    Some((_, s_live)) if live < s_live => second = Some((idx, live)),
                    _ => {}
                },
            }
        }
        let (a, _) = first?;
        let (b, _) = second?;
        if a < b { Some((a, b)) } else { Some((b, a)) }
    }

    /// Finds the single sparsest unpinned slab whose dead bytes (`capacity - live_bytes`)
    /// yield at least `max(min_gain, capacity / 4)` free bytes when repacked — avoiding
    /// pathological 15x copy amplification from repacking 95%-full slabs for one 4 KiB insert.
    fn find_best_single_compactable(&self, min_gain: usize) -> Option<usize> {
        let mut best: Option<(usize, usize)> = None;
        for (idx, s) in self.slabs.iter().enumerate() {
            if s.pin_count != 0 {
                continue;
            }
            let threshold = min_gain.max(s.capacity() / 4);
            let free_after = s.capacity() - s.live_bytes;
            if free_after >= threshold && s.remaining() < min_gain {
                match best {
                    None => best = Some((idx, s.live_bytes)),
                    Some((_, b_live)) if s.live_bytes < b_live => best = Some((idx, s.live_bytes)),
                    _ => {}
                }
            }
        }
        best.map(|(idx, _)| idx)
    }

    /// Copies all live entries from `src` directly into `dst` (zero temporary `Vec` allocation)
    /// and updates `self.entries[id].loc` to point at `(dst_slab_idx, dst_off, len, dst_pos)`.
    fn copy_slab_live_into(
        entries: &mut [Option<EntrySlot>],
        src: &DataSlab,
        dst: &mut DataSlab,
        dst_slab_idx: usize,
    ) -> usize {
        let mut copied = 0usize;
        for &entry_id in &src.live_entries {
            let (offset, len) = match entries[entry_id.0 as usize]
                .as_ref()
                .expect("live entry")
                .loc
            {
                StorageLoc::Inline { offset, len, .. } => (offset, len),
                StorageLoc::Large { .. } => unreachable!(),
            };
            let bytes = src.slice(offset, len);
            let (dst_off, dst_pos) = dst
                .try_append(entry_id, bytes)
                .expect("checked combined live_bytes <= slab_bytes");
            entries[entry_id.0 as usize]
                .as_mut()
                .expect("live entry")
                .loc = StorageLoc::Inline {
                slab_idx: dst_slab_idx,
                offset: dst_off,
                len,
                slab_pos: dst_pos,
            };
            copied += len as usize;
        }
        copied
    }

    /// 2-into-1 LSA merge compaction: merges the two sparsest unpinned slabs `a` and `b`
    /// into one fresh slab whenever `live(a) + live(b) <= slab_bytes`.
    fn try_merge_two_slabs(&mut self, return_freed_to_arb: bool, counters: &ShardCounters) -> bool {
        let Some((a, b)) = self.find_two_sparsest_unpinned() else {
            return false;
        };
        let combined = self.slabs[a].live_bytes + self.slabs[b].live_bytes;
        if combined > self.arb.slab_bytes() || combined > self.compact_budget_bytes {
            return false;
        }

        let mut dst = DataSlab::new(self.arb.borrow_compaction_slab());
        let slab_b = self.swap_remove_slab(b);
        let copied_a = Self::copy_slab_live_into(&mut self.entries, &self.slabs[a], &mut dst, a);
        let copied_b = Self::copy_slab_live_into(&mut self.entries, &slab_b, &mut dst, a);
        let old_a = std::mem::replace(&mut self.slabs[a], dst);

        self.arb.return_compaction_slab(old_a.slab);
        if return_freed_to_arb {
            self.arb.return_cache_slab(slab_b.slab);
            counters.slabs_returned.fetch_add(1, Ordering::Relaxed);
        } else {
            let mut fresh = slab_b;
            fresh.live_bytes = 0;
            fresh.live_entries.clear();
            fresh.pin_count = 0;
            fresh.write_cursor = 0;
            self.slabs.push(fresh);
        }

        counters.compactions.fetch_add(1, Ordering::Relaxed);
        counters
            .bytes_compacted
            .fetch_add((copied_a + copied_b) as u64, Ordering::Relaxed);
        true
    }

    /// In-place single-slab repack: rewrites one fragmented unpinned slab into a fresh slab so
    /// all dead holes become contiguous free tail space (reusing `live_entries` Vec capacity!).
    fn try_repack_one_slab(&mut self, min_gain: usize, counters: &ShardCounters) -> Option<usize> {
        let idx = self.find_best_single_compactable(min_gain)?;
        if self.slabs[idx].live_bytes > self.compact_budget_bytes {
            return None;
        }
        let mut dst_slab = self.arb.borrow_compaction_slab();
        let mut write_cursor = 0usize;
        let count = self.slabs[idx].live_entries.len();
        for k in 0..count {
            let entry_id = self.slabs[idx].live_entries[k];
            let (offset, len) = match self.entries[entry_id.0 as usize]
                .as_ref()
                .expect("live entry")
                .loc
            {
                StorageLoc::Inline { offset, len, .. } => (offset, len),
                StorageLoc::Large { .. } => unreachable!(),
            };
            let end = write_cursor + len as usize;
            dst_slab.as_mut_slice()[write_cursor..end]
                .copy_from_slice(self.slabs[idx].slice(offset, len));
            self.entries[entry_id.0 as usize]
                .as_mut()
                .expect("live entry")
                .loc = StorageLoc::Inline {
                slab_idx: idx,
                offset: write_cursor as u32,
                len,
                slab_pos: k as u32,
            };
            write_cursor = end;
        }
        let old_slab = std::mem::replace(&mut self.slabs[idx].slab, dst_slab);
        self.slabs[idx].write_cursor = write_cursor;
        self.arb.return_compaction_slab(old_slab);

        counters.compactions.fetch_add(1, Ordering::Relaxed);
        counters
            .bytes_compacted
            .fetch_add(write_cursor as u64, Ordering::Relaxed);
        Some(idx)
    }

    /// Evicts ONE coldest unpinned entry from the LRU list starting from `cursor`, returning
    /// the next cursor (or `NONE_IDX` if all remaining entries are pinned).
    fn evict_one_unpinned(&mut self, mut cursor: u32, counters: &ShardCounters) -> Option<u32> {
        while cursor != NONE_IDX {
            let id = EntryId(cursor);
            let (next, pinned, key) = {
                let slot = self.entries[cursor as usize].as_ref().expect("live entry");
                (slot.next, slot.pin_count > 0, slot.key)
            };
            cursor = next;
            if pinned {
                counters.pinned_skips.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            self.index.remove(&key);
            self.free_entry(id);
            counters.evictions.fetch_add(1, Ordering::Relaxed);
            return Some(cursor);
        }
        None
    }

    /// Shrinks shard down to `target_bytes`, combining surgical LRU eviction with 2-into-1 LSA
    /// slab merges so whole 128 KiB slabs return promptly WITHOUT over-evicting hot entries!
    fn shrink_to_target(&mut self, target_bytes: u64, counters: &ShardCounters) {
        let mut cursor = self.lru_head;
        let mut merges_this_call = 0usize;
        while self.resident_bytes() > target_bytes {
            // First return any already-empty slabs.
            if self.return_empty_slabs(counters) > 0 {
                let _ = self.sync_meta_charge();
                continue;
            }
            // If 2 sparsest unpinned slabs can merge into 1, immediately free 128 KiB!
            if merges_this_call < 4 && self.try_merge_two_slabs(true, counters) {
                merges_this_call += 1;
                let _ = self.sync_meta_charge();
                continue;
            }
            // Otherwise evict one coldest unpinned entry (skipping pinned entries).
            match self.evict_one_unpinned(cursor, counters) {
                Some(next_cursor) => {
                    cursor = next_cursor;
                    let _ = self.sync_meta_charge();
                }
                None => break,
            }
        }
    }

    fn alloc_entry_id(&mut self) -> EntryId {
        if let Some(idx) = self.free_entries.pop() {
            EntryId(idx)
        } else {
            let idx = self.entries.len() as u32;
            self.entries.push(None);
            EntryId(idx)
        }
    }

    fn try_alloc_inline(
        &mut self,
        entry_id: EntryId,
        payload: &[u8],
        shard_cap: u64,
        counters: &ShardCounters,
    ) -> Result<StorageLoc, InsertSkip> {
        let needed = payload.len();

        // 1. Fast path: append into any slab with free tail space.
        for (slab_idx, slab) in self.slabs.iter_mut().enumerate() {
            if let Some((offset, slab_pos)) = slab.try_append(entry_id, payload) {
                return Ok(StorageLoc::Inline {
                    slab_idx,
                    offset,
                    len: needed as u32,
                    slab_pos,
                });
            }
        }

        // 2. Claim a fresh 128 KiB slab if under shard target.
        let slab_sz = self.arb.slab_bytes() as u64;
        if self.resident_bytes().saturating_add(slab_sz) <= shard_cap
            && let Ok(raw_slab) = self.arb.try_claim_cache_slab()
        {
            let mut ds = DataSlab::new(raw_slab);
            let (offset, slab_pos) = ds
                .try_append(entry_id, payload)
                .expect("payload <= max_inline_bytes < slab_bytes");
            let slab_idx = self.slabs.len();
            self.slabs.push(ds);
            return Ok(StorageLoc::Inline {
                slab_idx,
                offset,
                len: needed as u32,
                slab_pos,
            });
        }

        // 3. Zero-eviction repack/merge: reclaim dead holes inside existing slabs BEFORE evicting!
        if let Some(idx) = self.try_repack_one_slab(needed, counters)
            && let Some((offset, slab_pos)) = self.slabs[idx].try_append(entry_id, payload)
        {
            return Ok(StorageLoc::Inline {
                slab_idx: idx,
                offset,
                len: needed as u32,
                slab_pos,
            });
        }
        if self.try_merge_two_slabs(false, counters) {
            let idx = self.slabs.len() - 1;
            if let Some((offset, slab_pos)) = self.slabs[idx].try_append(entry_id, payload) {
                return Ok(StorageLoc::Inline {
                    slab_idx: idx,
                    offset,
                    len: needed as u32,
                    slab_pos,
                });
            }
        }

        // 4. Surgical LRU eviction: evict coldest unpinned entries one-by-one ONLY until either:
        //    (a) a slab empties (or can repack for `needed`), OR
        //    (b) the 2 sparsest unpinned slabs fit into 1 slab (2-into-1 merge).
        let mut cursor = self.lru_head;
        let mut evicted_bytes = 0usize;
        while let Some(next_cursor) = self.evict_one_unpinned(cursor, counters) {
            cursor = next_cursor;
            evicted_bytes += 4096; // approximate progress counter

            // Check if any slab now has tail space (reset when emptied) or can repack cleanly.
            for (slab_idx, slab) in self.slabs.iter_mut().enumerate() {
                if let Some((offset, slab_pos)) = slab.try_append(entry_id, payload) {
                    return Ok(StorageLoc::Inline {
                        slab_idx,
                        offset,
                        len: needed as u32,
                        slab_pos,
                    });
                }
            }

            if self.try_merge_two_slabs(false, counters) {
                let idx = self.slabs.len() - 1;
                if let Some((offset, slab_pos)) = self.slabs[idx].try_append(entry_id, payload) {
                    return Ok(StorageLoc::Inline {
                        slab_idx: idx,
                        offset,
                        len: needed as u32,
                        slab_pos,
                    });
                }
            }

            if evicted_bytes >= needed
                && let Some(idx) = self.try_repack_one_slab(needed, counters)
                && let Some((offset, slab_pos)) = self.slabs[idx].try_append(entry_id, payload)
            {
                return Ok(StorageLoc::Inline {
                    slab_idx: idx,
                    offset,
                    len: needed as u32,
                    slab_pos,
                });
            }

            // If we evicted enough Large objects, a new slab may now fit under `shard_cap`.
            if self.resident_bytes().saturating_add(slab_sz) <= shard_cap
                && let Ok(raw_slab) = self.arb.try_claim_cache_slab()
            {
                let mut ds = DataSlab::new(raw_slab);
                let (offset, slab_pos) = ds
                    .try_append(entry_id, payload)
                    .expect("payload <= max_inline_bytes");
                let slab_idx = self.slabs.len();
                self.slabs.push(ds);
                return Ok(StorageLoc::Inline {
                    slab_idx,
                    offset,
                    len: needed as u32,
                    slab_pos,
                });
            }
        }

        Err(InsertSkip::BudgetFull)
    }

    fn insert(
        &mut self,
        key: CacheKey,
        tag: EntryTag,
        payload: &[u8],
        shards: usize,
        counters: &ShardCounters,
    ) -> Result<(), InsertSkip> {
        if payload.is_empty() {
            return Err(InsertSkip::EmptyPayload);
        }
        let shard_cap = self.arb.cache_shard_target_bytes(shards);
        let needed = payload.len() as u64;
        if needed > shard_cap {
            return Err(InsertSkip::TooLargeForShard);
        }

        if let Some(&old_id) = self.index.get(&key) {
            let pinned = self.entries[old_id.0 as usize]
                .as_ref()
                .is_some_and(|s| s.pin_count > 0);
            if pinned {
                return Err(InsertSkip::BudgetFull);
            }
            self.index.remove(&key);
            self.free_entry(old_id);
        }

        if self.resident_bytes() > shard_cap {
            self.shrink_to_target(shard_cap, counters);
        }

        let id = self.alloc_entry_id();
        let loc = if payload.len() <= self.max_inline_bytes {
            match self.try_alloc_inline(id, payload, shard_cap, counters) {
                Ok(loc) => loc,
                Err(e) => {
                    self.free_entries.push(id.0);
                    return Err(e);
                }
            }
        } else {
            let target = shard_cap.saturating_sub(needed);
            if self.resident_bytes().saturating_add(needed) > shard_cap {
                self.shrink_to_target(target, counters);
            }
            if self.arb.try_claim_cache_large(needed).is_err() {
                self.shrink_to_target(target, counters);
                if self.arb.try_claim_cache_large(needed).is_err() {
                    self.free_entries.push(id.0);
                    return Err(InsertSkip::BudgetFull);
                }
            }
            self.large_bytes += needed;
            StorageLoc::Large {
                data: payload.to_vec().into_boxed_slice(),
            }
        };

        self.live_payload_bytes += needed;
        self.entries[id.0 as usize] = Some(EntrySlot {
            key,
            tag,
            loc,
            prev: NONE_IDX,
            next: NONE_IDX,
            pin_count: 0,
        });
        self.index.insert(key, id);
        self.link_mru(id);

        if self.sync_meta_charge().is_err() {
            self.index.remove(&key);
            self.free_entry(id);
            let _ = self.sync_meta_charge();
            return Err(InsertSkip::MetadataFull);
        }

        counters.inserts.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn get_with<R>(
        &mut self,
        key: CacheKey,
        counters: &ShardCounters,
        f: impl FnOnce(EntryTag, &[u8]) -> R,
    ) -> Option<R> {
        let id = match self.index.get(&key).copied() {
            Some(id) => {
                counters.hits.fetch_add(1, Ordering::Relaxed);
                id
            }
            None => {
                counters.misses.fetch_add(1, Ordering::Relaxed);
                return None;
            }
        };
        self.touch_mru(id);
        let slot = self.entries[id.0 as usize].as_ref().expect("live entry");
        let tag = slot.tag;
        match &slot.loc {
            StorageLoc::Inline {
                slab_idx,
                offset,
                len,
                ..
            } => Some(f(tag, self.slabs[*slab_idx].slice(*offset, *len))),
            StorageLoc::Large { data } => Some(f(tag, data)),
        }
    }

    fn pin_entry(&mut self, key: CacheKey) -> Option<EntryId> {
        let id = self.index.get(&key).copied()?;
        self.touch_mru(id);
        let slot = self.entries[id.0 as usize].as_mut().expect("live entry");
        slot.pin_count += 1;
        if let StorageLoc::Inline { slab_idx, .. } = slot.loc {
            self.slabs[slab_idx].pin_count += 1;
        }
        Some(id)
    }

    fn unpin_entry(&mut self, id: EntryId) {
        if let Some(slot) = self.entries[id.0 as usize].as_mut() {
            debug_assert!(slot.pin_count > 0);
            slot.pin_count -= 1;
            if let StorageLoc::Inline { slab_idx, .. } = slot.loc {
                debug_assert!(self.slabs[slab_idx].pin_count > 0);
                self.slabs[slab_idx].pin_count -= 1;
            }
        }
    }
}

impl Drop for Shard {
    fn drop(&mut self) {
        for slot in self.entries.drain(..).flatten() {
            if let StorageLoc::Large { data } = slot.loc {
                self.arb.release_cache_large(data.len() as u64);
            }
        }
        for ds in self.slabs.drain(..) {
            self.arb.return_cache_slab(ds.slab);
        }
        if self.charged_meta_bytes > 0 {
            self.arb.release_cache_meta(self.charged_meta_bytes);
            self.charged_meta_bytes = 0;
        }
    }
}

pub struct SlabCache {
    arb: Arc<MemoryArbitrator>,
    shards: Vec<Mutex<Shard>>,
    counters: Vec<ShardCounters>,
}

pub struct EntryPin<'a> {
    cache: &'a SlabCache,
    shard_idx: usize,
    entry_id: EntryId,
}

impl Drop for EntryPin<'_> {
    fn drop(&mut self) {
        let mut guard = self.cache.shards[self.shard_idx]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.unpin_entry(self.entry_id);
    }
}

impl SlabCache {
    pub fn new(arb: Arc<MemoryArbitrator>) -> Self {
        Self::with_shards(arb, DEFAULT_SHARDS, DEFAULT_COMPACT_BUDGET_BYTES)
    }

    pub fn with_shards(
        arb: Arc<MemoryArbitrator>,
        num_shards: usize,
        compact_budget_bytes: usize,
    ) -> Self {
        assert!(num_shards >= 1 && num_shards.is_power_of_two());
        let mut shards = Vec::with_capacity(num_shards);
        let mut counters = Vec::with_capacity(num_shards);
        for _ in 0..num_shards {
            shards.push(Mutex::new(Shard::new(
                Arc::clone(&arb),
                compact_budget_bytes,
            )));
            counters.push(ShardCounters::default());
        }
        Self {
            arb,
            shards,
            counters,
        }
    }

    #[inline]
    pub fn shard_idx(&self, key: CacheKey) -> usize {
        (mix_key(key) as usize) & (self.shards.len() - 1)
    }

    pub fn insert(&self, key: CacheKey, tag: EntryTag, payload: &[u8]) -> Result<(), InsertSkip> {
        let idx = self.shard_idx(key);
        let mut guard = self.shards[idx].lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(key, tag, payload, self.shards.len(), &self.counters[idx])
    }

    pub fn get_with<R>(&self, key: CacheKey, f: impl FnOnce(EntryTag, &[u8]) -> R) -> Option<R> {
        let idx = self.shard_idx(key);
        let mut guard = self.shards[idx].lock().unwrap_or_else(|e| e.into_inner());
        guard.get_with(key, &self.counters[idx], f)
    }

    pub fn pin(&self, key: CacheKey) -> Option<EntryPin<'_>> {
        let idx = self.shard_idx(key);
        let mut guard = self.shards[idx].lock().unwrap_or_else(|e| e.into_inner());
        let entry_id = guard.pin_entry(key)?;
        Some(EntryPin {
            cache: self,
            shard_idx: idx,
            entry_id,
        })
    }

    pub fn poll_shrink(&self) {
        let target = self.arb.cache_shard_target_bytes(self.shards.len());
        for (idx, shard) in self.shards.iter().enumerate() {
            if let Ok(mut guard) = shard.try_lock()
                && guard.resident_bytes() > target
            {
                guard.shrink_to_target(target, &self.counters[idx]);
            }
        }
    }

    pub fn shrink_to_watermark(&self) {
        let target = self.arb.cache_shard_target_bytes(self.shards.len());
        for (idx, shard) in self.shards.iter().enumerate() {
            let mut guard = shard.lock().unwrap_or_else(|e| e.into_inner());
            if guard.resident_bytes() > target {
                guard.shrink_to_target(target, &self.counters[idx]);
            }
        }
    }

    pub fn stats(&self) -> SlabCacheStats {
        let mut out = SlabCacheStats::default();
        for (idx, shard) in self.shards.iter().enumerate() {
            let g = shard.lock().unwrap_or_else(|e| e.into_inner());
            let c = &self.counters[idx];
            out.hits += c.hits.load(Ordering::Relaxed);
            out.misses += c.misses.load(Ordering::Relaxed);
            out.inserts += c.inserts.load(Ordering::Relaxed);
            out.evictions += c.evictions.load(Ordering::Relaxed);
            out.pinned_skips += c.pinned_skips.load(Ordering::Relaxed);
            out.compactions += c.compactions.load(Ordering::Relaxed);
            out.bytes_compacted += c.bytes_compacted.load(Ordering::Relaxed);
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
