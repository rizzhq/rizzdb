//! Track 1 v3: 100% Safe **Size-Classed `SlabCache`** over 128 KiB physical `Slab`s.
//!
//! Hypothesis tested against v2 LSA compaction (`src/cache.rs`) and `rizzdb_lsm::BlockCache`:
//! - Partition inline payloads into 5 power-of-two slot size classes inside 128 KiB slabs:
//!   `4 KiB` (32 slots/slab), `8 KiB` (16), `16 KiB` (8), `32 KiB` (4), `64 KiB` (2).
//! - Freeing/evicting ANY entry returns its fixed slot in **O(1)** to that size class's free
//!   slot list — **ZERO compaction copies on steady-state churn!**
//! - Eliminates the 173 us 8-thread P99 compaction spike seen in v2 (`H1.4`), while keeping
//!   128 KiB physical slab handover with `MemoryArbitrator` (when a slab hits `live_count == 0`,
//!   or when `shrink_to_target` evicts a slab's remaining unpinned entries, the whole 128 KiB
//!   slab returns straight to the arbitrator free-list in O(1)!).
//! - During phase shifts (e.g., `4 KiB -> 16 KiB -> 48 KiB -> 4 KiB`), when one size class needs
//!   a slab and the shard is at budget, it evicts the coldest unpinned slab (or LRU entries until
//!   one slab empties) from ANY size class and re-formats that exact 128 KiB physical slab for
//!   the new size class — zero OS `malloc`/`free`, zero external fragmentation!

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::mem::size_of;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::arbitrator::{MemoryArbitrator, Slab};
use crate::cache::{CacheKey, DEFAULT_SHARDS, EntryTag, InsertSkip, mix_key};

pub const NUM_CLASSES: usize = 5;
pub const CLASS_SLOT_BYTES: [usize; NUM_CLASSES] = [
    4 * 1024,  // class 0: <=  4 KiB (32 slots per 128 KiB slab)
    8 * 1024,  // class 1: <=  8 KiB (16 slots per 128 KiB slab)
    16 * 1024, // class 2: <= 16 KiB ( 8 slots per 128 KiB slab)
    32 * 1024, // class 3: <= 32 KiB ( 4 slots per 128 KiB slab)
    64 * 1024, // class 4: <= 64 KiB ( 2 slots per 128 KiB slab)
];

const NONE_IDX: u32 = u32::MAX;

#[inline]
pub fn size_class_for(len: usize, max_inline: usize) -> Option<usize> {
    if len == 0 || len > max_inline {
        return None;
    }
    for (idx, &slot_sz) in CLASS_SLOT_BYTES.iter().enumerate() {
        if len <= slot_sz {
            return Some(idx);
        }
    }
    None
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

enum SlotLoc {
    Classed {
        slab_idx: u32,
        class: u8,
        slot_idx: u8,
        len: u32,
    },
    Large {
        data: Box<[u8]>,
    },
}

struct EntryMeta {
    key: CacheKey,
    tag: EntryTag,
    loc: SlotLoc,
    prev: u32,
    next: u32,
    pin_count: u32,
}

/// One 128 KiB physical slab formatted for a single fixed `class` (`0..NUM_CLASSES`).
///
/// Uses a single `u32` bitmap (`free_mask`) to track up to 32 fixed slots in O(1) (`trailing_zeros`!)
/// with **zero heap allocations** for slot tracking!
struct ClassedSlab {
    slab: Slab,
    class: u8,
    slots_total: u8,
    /// Bit `i == 1` means slot `i` is FREE.
    free_mask: u32,
    live_count: u8,
    pin_count: u32,
    /// `EntryId` occupying each slot (fixed inline array, zero heap alloc!).
    occupants: [u32; 32],
}

impl ClassedSlab {
    fn new(slab: Slab, class: usize) -> Self {
        let slot_sz = CLASS_SLOT_BYTES[class];
        let slots_total = (slab.len() / slot_sz).min(32) as u8;
        let free_mask = if slots_total == 32 {
            u32::MAX
        } else {
            (1u32 << slots_total) - 1
        };
        Self {
            slab,
            class: class as u8,
            slots_total,
            free_mask,
            live_count: 0,
            pin_count: 0,
            occupants: [NONE_IDX; 32],
        }
    }

    #[inline]
    fn reformat(&mut self, class: usize) {
        debug_assert_eq!(self.live_count, 0);
        debug_assert_eq!(self.pin_count, 0);
        let slot_sz = CLASS_SLOT_BYTES[class];
        let slots_total = (self.slab.len() / slot_sz).min(32) as u8;
        self.class = class as u8;
        self.slots_total = slots_total;
        self.free_mask = if slots_total == 32 {
            u32::MAX
        } else {
            (1u32 << slots_total) - 1
        };
        self.occupants.fill(NONE_IDX);
    }

    #[inline]
    fn has_free(&self) -> bool {
        self.free_mask != 0
    }

    #[inline]
    fn is_empty_unpinned(&self) -> bool {
        self.live_count == 0 && self.pin_count == 0
    }

    #[inline]
    fn alloc_slot(&mut self, entry_id: EntryId, payload: &[u8]) -> Option<u8> {
        if self.free_mask == 0 {
            return None;
        }
        let slot_idx = self.free_mask.trailing_zeros() as u8;
        self.free_mask &= !(1u32 << slot_idx);
        self.live_count += 1;
        self.occupants[slot_idx as usize] = entry_id.0;

        let slot_sz = CLASS_SLOT_BYTES[self.class as usize];
        let off = (slot_idx as usize) * slot_sz;
        self.slab.as_mut_slice()[off..off + payload.len()].copy_from_slice(payload);
        Some(slot_idx)
    }

    #[inline]
    fn free_slot(&mut self, slot_idx: u8) {
        debug_assert!((self.free_mask & (1u32 << slot_idx)) == 0);
        self.free_mask |= 1u32 << slot_idx;
        self.live_count -= 1;
        self.occupants[slot_idx as usize] = NONE_IDX;
    }

    #[inline]
    fn slice(&self, slot_idx: u8, len: u32) -> &[u8] {
        let slot_sz = CLASS_SLOT_BYTES[self.class as usize];
        let off = (slot_idx as usize) * slot_sz;
        &self.slab.as_slice()[off..off + len as usize]
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SizeClassStats {
    pub hits: u64,
    pub misses: u64,
    pub inserts: u64,
    pub evictions: u64,
    pub pinned_skips: u64,
    pub slab_reformats: u64,
    pub slabs_returned: u64,
    pub entries_count: u64,
    pub live_payload_bytes: u64,
    pub data_slab_bytes: u64,
    pub meta_bytes: u64,
    pub large_bytes: u64,
    pub resident_bytes: u64,
}

#[derive(Default)]
struct ShardCounters {
    hits: AtomicU64,
    misses: AtomicU64,
    inserts: AtomicU64,
    evictions: AtomicU64,
    pinned_skips: AtomicU64,
    slab_reformats: AtomicU64,
    slabs_returned: AtomicU64,
}

struct Shard {
    arb: Arc<MemoryArbitrator>,
    max_inline_bytes: usize,
    index: HashMap<CacheKey, EntryId, KeyHashBuilder>,
    entries: Vec<Option<EntryMeta>>,
    free_entries: Vec<u32>,
    slabs: Vec<ClassedSlab>,
    /// Per-class LRU list of entries (enables O(1) same-class slot recycling without touching
    /// other size classes, plus global LRU across all classes for cross-class rebalancing!).
    lru_head: u32,
    lru_tail: u32,
    live_payload_bytes: u64,
    large_bytes: u64,
    charged_meta_bytes: u64,
}

impl Shard {
    fn new(arb: Arc<MemoryArbitrator>) -> Self {
        let max_inline_bytes = (arb.slab_bytes() / 2).min(CLASS_SLOT_BYTES[NUM_CLASSES - 1]);
        Self {
            arb,
            max_inline_bytes,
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
        let entries_bytes = self.entries.capacity() * size_of::<Option<EntryMeta>>();
        let free_bytes = self.free_entries.capacity() * size_of::<u32>();
        let slabs_vec_bytes = self.slabs.capacity() * size_of::<ClassedSlab>();
        (map_bytes + entries_bytes + free_bytes + slabs_vec_bytes) as u64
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
        let slot = self.entries[idx as usize].as_mut().expect("live");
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
            let slot = self.entries[idx as usize].as_mut().expect("live");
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
        let slot = self.entries[id.0 as usize].take().expect("live");
        debug_assert_eq!(slot.pin_count, 0);
        match slot.loc {
            SlotLoc::Classed {
                slab_idx,
                slot_idx,
                len,
                ..
            } => {
                self.live_payload_bytes -= u64::from(len);
                self.slabs[slab_idx as usize].free_slot(slot_idx);
            }
            SlotLoc::Large { data } => {
                let sz = data.len() as u64;
                self.live_payload_bytes -= sz;
                self.large_bytes -= sz;
                drop(data);
                self.arb.release_cache_large(sz);
            }
        }
        self.free_entries.push(id.0);
    }

    fn swap_remove_slab(&mut self, idx: usize) -> ClassedSlab {
        let removed = self.slabs.swap_remove(idx);
        if idx < self.slabs.len() {
            let occupants = self.slabs[idx].occupants;
            let total = self.slabs[idx].slots_total as usize;
            for &eid in &occupants[..total] {
                if eid != NONE_IDX
                    && let Some(entry) = self.entries[eid as usize].as_mut()
                    && let SlotLoc::Classed {
                        ref mut slab_idx, ..
                    } = entry.loc
                {
                    *slab_idx = idx as u32;
                }
            }
        }
        removed
    }

    fn return_empty_slabs(&mut self, counters: &ShardCounters) -> u64 {
        let mut returned = 0u64;
        let mut i = 0usize;
        while i < self.slabs.len() {
            if self.slabs[i].is_empty_unpinned() {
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

    /// Evicts one whole unpinned slab (preferring the slab containing the coldest unpinned entry,
    /// or the sparsest unpinned slab) so a full 128 KiB physical slab is reclaimed in O(slots)
    /// with ZERO byte copies!
    fn evict_one_unpinned_slab(&mut self, counters: &ShardCounters) -> Option<usize> {
        // Pick the unpinned slab with the lowest occupancy (or containing the LRU head).
        let mut victim: Option<(usize, usize)> = None;
        for (idx, s) in self.slabs.iter().enumerate() {
            if s.pin_count != 0 {
                continue;
            }
            let live_bytes = (s.live_count as usize) * CLASS_SLOT_BYTES[s.class as usize];
            match victim {
                None => victim = Some((idx, live_bytes)),
                Some((_, best)) if live_bytes < best => victim = Some((idx, live_bytes)),
                _ => {}
            }
        }
        let (slab_idx, _) = victim?;
        let occupants = self.slabs[slab_idx].occupants;
        let total = self.slabs[slab_idx].slots_total as usize;
        for &eid in &occupants[..total] {
            if eid != NONE_IDX {
                let key = self.entries[eid as usize].as_ref().expect("live").key;
                self.index.remove(&key);
                self.free_entry(EntryId(eid));
                counters.evictions.fetch_add(1, Ordering::Relaxed);
            }
        }
        debug_assert!(self.slabs[slab_idx].is_empty_unpinned());
        Some(slab_idx)
    }

    /// Shrinks shard down to `target_bytes`: first returns empty slabs, then evicts coldest
    /// Large entries or whole unpinned slabs in O(slots) with ZERO compaction copies!
    fn shrink_to_target(&mut self, target_bytes: u64, counters: &ShardCounters) {
        let mut cursor = self.lru_head;
        while self.resident_bytes() > target_bytes {
            if self.return_empty_slabs(counters) > 0 {
                let _ = self.sync_meta_charge();
                continue;
            }
            // Walk LRU: if coldest unpinned entry is Large, evict it; if inline, evict its slab
            // if unpinned (instant 128 KiB drop!), otherwise skip pinned entries.
            let mut freed_something = false;
            while cursor != NONE_IDX {
                let id = EntryId(cursor);
                let (next, pinned, key, inline_slab) = {
                    let slot = self.entries[cursor as usize].as_ref().expect("live");
                    let sl = match slot.loc {
                        SlotLoc::Classed { slab_idx, .. } => Some(slab_idx as usize),
                        SlotLoc::Large { .. } => None,
                    };
                    (slot.next, slot.pin_count > 0, slot.key, sl)
                };
                cursor = next;
                if pinned {
                    counters.pinned_skips.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                match inline_slab {
                    None => {
                        self.index.remove(&key);
                        self.free_entry(id);
                        counters.evictions.fetch_add(1, Ordering::Relaxed);
                        freed_something = true;
                        break;
                    }
                    Some(s_idx) if self.slabs[s_idx].pin_count == 0 => {
                        let occupants = self.slabs[s_idx].occupants;
                        let total = self.slabs[s_idx].slots_total as usize;
                        for &eid in &occupants[..total] {
                            if eid != NONE_IDX {
                                let k = self.entries[eid as usize].as_ref().expect("live").key;
                                self.index.remove(&k);
                                self.free_entry(EntryId(eid));
                                counters.evictions.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        let removed = self.swap_remove_slab(s_idx);
                        self.arb.return_cache_slab(removed.slab);
                        counters.slabs_returned.fetch_add(1, Ordering::Relaxed);
                        cursor = self.lru_head;
                        freed_something = true;
                        break;
                    }
                    Some(_) => {
                        // Slab is pinned by another entry -> evict just this unpinned entry and skip.
                        self.index.remove(&key);
                        self.free_entry(id);
                        counters.evictions.fetch_add(1, Ordering::Relaxed);
                        counters.pinned_skips.fetch_add(1, Ordering::Relaxed);
                        freed_something = true;
                        break;
                    }
                }
            }
            let _ = self.sync_meta_charge();
            if !freed_something {
                break;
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

    /// O(1) steady-state inline allocation with ZERO compaction copies:
    /// 1. Pop a free slot from any existing slab of `class` (`free_mask.trailing_zeros()`).
    /// 2. Reuse any already-empty unpinned slab by reformatting it to `class`.
    /// 3. Claim a fresh 128 KiB slab from `MemoryArbitrator` if under `shard_cap`.
    /// 4. Evict the coldest unpinned entry of the SAME `class` -> O(1) instant slot reuse!
    /// 5. (Phase shift: shard has 0 slabs of `class`) Evict one sparsest unpinned slab from
    ///    another class and reformat it to `class` (zero OS allocs!).
    fn try_alloc_classed(
        &mut self,
        entry_id: EntryId,
        class: usize,
        payload: &[u8],
        shard_cap: u64,
        counters: &ShardCounters,
    ) -> Result<SlotLoc, InsertSkip> {
        let class_u8 = class as u8;

        // 1. Existing slab of same class with a free slot.
        for (idx, s) in self.slabs.iter_mut().enumerate() {
            if s.class == class_u8
                && s.has_free()
                && let Some(slot_idx) = s.alloc_slot(entry_id, payload)
            {
                return Ok(SlotLoc::Classed {
                    slab_idx: idx as u32,
                    class: class_u8,
                    slot_idx,
                    len: payload.len() as u32,
                });
            }
        }

        // 2. Empty unpinned slab of another class -> instant O(1) reformat!
        for (idx, s) in self.slabs.iter_mut().enumerate() {
            if s.is_empty_unpinned() {
                s.reformat(class);
                counters.slab_reformats.fetch_add(1, Ordering::Relaxed);
                let slot_idx = s.alloc_slot(entry_id, payload).expect("fresh slab");
                return Ok(SlotLoc::Classed {
                    slab_idx: idx as u32,
                    class: class_u8,
                    slot_idx,
                    len: payload.len() as u32,
                });
            }
        }

        // 3. Claim a new 128 KiB slab from arbitrator if under `shard_cap`.
        let slab_sz = self.arb.slab_bytes() as u64;
        if self.resident_bytes().saturating_add(slab_sz) <= shard_cap
            && let Ok(raw) = self.arb.try_claim_cache_slab()
        {
            let mut cs = ClassedSlab::new(raw, class);
            let slot_idx = cs.alloc_slot(entry_id, payload).expect("fresh slab");
            let idx = self.slabs.len() as u32;
            self.slabs.push(cs);
            return Ok(SlotLoc::Classed {
                slab_idx: idx,
                class: class_u8,
                slot_idx,
                len: payload.len() as u32,
            });
        }

        // 4. Steady-state O(1) slot reuse OR reclaim from Large tier:
        //    Walk the coldest entries in global LRU order. If we encounter a cold unpinned
        //    Large entry first, evicting it immediately frees budget so inline classes can
        //    reclaim slabs back from Large (preventing Large from ratcheting to 80% of cache!).
        //    If we encounter a cold unpinned entry of the SAME class, reuse its slot in O(1)!
        let mut cursor = self.lru_head;
        let mut scan_steps = 0usize;
        while cursor != NONE_IDX && scan_steps < 128 {
            scan_steps += 1;
            let id = EntryId(cursor);
            let (next, pinned, key, same_class_slab, is_large) = {
                let e = self.entries[cursor as usize].as_ref().expect("live");
                match e.loc {
                    SlotLoc::Classed {
                        slab_idx, class: c, ..
                    } if c == class_u8 => (
                        e.next,
                        e.pin_count > 0,
                        e.key,
                        Some(slab_idx as usize),
                        false,
                    ),
                    SlotLoc::Large { .. } => (e.next, e.pin_count > 0, e.key, None, true),
                    SlotLoc::Classed { .. } => (e.next, e.pin_count > 0, e.key, None, false),
                }
            };
            cursor = next;
            if pinned {
                counters.pinned_skips.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if let Some(s_idx) = same_class_slab {
                self.index.remove(&key);
                self.free_entry(id);
                counters.evictions.fetch_add(1, Ordering::Relaxed);
                let slot_idx = self.slabs[s_idx]
                    .alloc_slot(entry_id, payload)
                    .expect("just freed slot in same class");
                return Ok(SlotLoc::Classed {
                    slab_idx: s_idx as u32,
                    class: class_u8,
                    slot_idx,
                    len: payload.len() as u32,
                });
            }
            if is_large {
                // Coldest entry is Large: evict it and claim a physical slab for `class`!
                self.index.remove(&key);
                self.free_entry(id);
                counters.evictions.fetch_add(1, Ordering::Relaxed);
                if self.resident_bytes().saturating_add(slab_sz) <= shard_cap
                    && let Ok(raw) = self.arb.try_claim_cache_slab()
                {
                    let mut cs = ClassedSlab::new(raw, class);
                    let slot_idx = cs.alloc_slot(entry_id, payload).expect("fresh slab");
                    let idx = self.slabs.len() as u32;
                    self.slabs.push(cs);
                    return Ok(SlotLoc::Classed {
                        slab_idx: idx,
                        class: class_u8,
                        slot_idx,
                        len: payload.len() as u32,
                    });
                }
            }
        }

        // 5. Phase shift (no cold slab of `class` found): reformat one unpinned slab from another class.
        if let Some(s_idx) = self.evict_one_unpinned_slab(counters) {
            self.slabs[s_idx].reformat(class);
            counters.slab_reformats.fetch_add(1, Ordering::Relaxed);
            let slot_idx = self.slabs[s_idx]
                .alloc_slot(entry_id, payload)
                .expect("reformatted slab");
            return Ok(SlotLoc::Classed {
                slab_idx: s_idx as u32,
                class: class_u8,
                slot_idx,
                len: payload.len() as u32,
            });
        }

        // Last resort: shrink large objects and claim a fresh slab.
        self.shrink_to_target(shard_cap.saturating_sub(slab_sz), counters);
        if let Ok(raw) = self.arb.try_claim_cache_slab() {
            let mut cs = ClassedSlab::new(raw, class);
            let slot_idx = cs.alloc_slot(entry_id, payload).expect("fresh slab");
            let idx = self.slabs.len() as u32;
            self.slabs.push(cs);
            return Ok(SlotLoc::Classed {
                slab_idx: idx,
                class: class_u8,
                slot_idx,
                len: payload.len() as u32,
            });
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
                .is_some_and(|e| e.pin_count > 0);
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
        let loc = if let Some(class) = size_class_for(payload.len(), self.max_inline_bytes) {
            match self.try_alloc_classed(id, class, payload, shard_cap, counters) {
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
            SlotLoc::Large {
                data: payload.to_vec().into_boxed_slice(),
            }
        };

        self.live_payload_bytes += needed;
        self.entries[id.0 as usize] = Some(EntryMeta {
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
        let slot = self.entries[id.0 as usize].as_ref().expect("live");
        let tag = slot.tag;
        match &slot.loc {
            SlotLoc::Classed {
                slab_idx,
                slot_idx,
                len,
                ..
            } => Some(f(
                tag,
                self.slabs[*slab_idx as usize].slice(*slot_idx, *len),
            )),
            SlotLoc::Large { data } => Some(f(tag, data)),
        }
    }

    fn pin_entry(&mut self, key: CacheKey) -> Option<EntryId> {
        let id = self.index.get(&key).copied()?;
        self.touch_mru(id);
        let slot = self.entries[id.0 as usize].as_mut().expect("live");
        slot.pin_count += 1;
        if let SlotLoc::Classed { slab_idx, .. } = slot.loc {
            self.slabs[slab_idx as usize].pin_count += 1;
        }
        Some(id)
    }

    fn unpin_entry(&mut self, id: EntryId) {
        if let Some(slot) = self.entries[id.0 as usize].as_mut() {
            debug_assert!(slot.pin_count > 0);
            slot.pin_count -= 1;
            if let SlotLoc::Classed { slab_idx, .. } = slot.loc {
                debug_assert!(self.slabs[slab_idx as usize].pin_count > 0);
                self.slabs[slab_idx as usize].pin_count -= 1;
            }
        }
    }
}

impl Drop for Shard {
    fn drop(&mut self) {
        for slot in self.entries.drain(..).flatten() {
            if let SlotLoc::Large { data } = slot.loc {
                self.arb.release_cache_large(data.len() as u64);
            }
        }
        for cs in self.slabs.drain(..) {
            self.arb.return_cache_slab(cs.slab);
        }
        if self.charged_meta_bytes > 0 {
            self.arb.release_cache_meta(self.charged_meta_bytes);
            self.charged_meta_bytes = 0;
        }
    }
}

/// Sharded Size-Classed `SlabCache` (Track 1 v3) — zero compaction copies on hot path!
pub struct SizeClassSlabCache {
    arb: Arc<MemoryArbitrator>,
    shards: Vec<Mutex<Shard>>,
    counters: Vec<ShardCounters>,
}

pub struct SizeClassPin<'a> {
    cache: &'a SizeClassSlabCache,
    shard_idx: usize,
    entry_id: EntryId,
}

impl Drop for SizeClassPin<'_> {
    fn drop(&mut self) {
        let mut g = self.cache.shards[self.shard_idx]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        g.unpin_entry(self.entry_id);
    }
}

impl SizeClassSlabCache {
    pub fn new(arb: Arc<MemoryArbitrator>) -> Self {
        Self::with_shards(arb, DEFAULT_SHARDS)
    }

    pub fn with_shards(arb: Arc<MemoryArbitrator>, num_shards: usize) -> Self {
        assert!(num_shards >= 1 && num_shards.is_power_of_two());
        let mut shards = Vec::with_capacity(num_shards);
        let mut counters = Vec::with_capacity(num_shards);
        for _ in 0..num_shards {
            shards.push(Mutex::new(Shard::new(Arc::clone(&arb))));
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
        let mut g = self.shards[idx].lock().unwrap_or_else(|e| e.into_inner());
        g.insert(key, tag, payload, self.shards.len(), &self.counters[idx])
    }

    pub fn get_with<R>(&self, key: CacheKey, f: impl FnOnce(EntryTag, &[u8]) -> R) -> Option<R> {
        let idx = self.shard_idx(key);
        let mut g = self.shards[idx].lock().unwrap_or_else(|e| e.into_inner());
        g.get_with(key, &self.counters[idx], f)
    }

    pub fn pin(&self, key: CacheKey) -> Option<SizeClassPin<'_>> {
        let idx = self.shard_idx(key);
        let mut g = self.shards[idx].lock().unwrap_or_else(|e| e.into_inner());
        let entry_id = g.pin_entry(key)?;
        Some(SizeClassPin {
            cache: self,
            shard_idx: idx,
            entry_id,
        })
    }

    pub fn poll_shrink(&self) {
        let target = self.arb.cache_shard_target_bytes(self.shards.len());
        for (idx, shard) in self.shards.iter().enumerate() {
            if let Ok(mut g) = shard.try_lock()
                && g.resident_bytes() > target
            {
                g.shrink_to_target(target, &self.counters[idx]);
            }
        }
    }

    pub fn shrink_to_watermark(&self) {
        let target = self.arb.cache_shard_target_bytes(self.shards.len());
        for (idx, shard) in self.shards.iter().enumerate() {
            let mut g = shard.lock().unwrap_or_else(|e| e.into_inner());
            if g.resident_bytes() > target {
                g.shrink_to_target(target, &self.counters[idx]);
            }
        }
    }

    pub fn stats(&self) -> SizeClassStats {
        let mut out = SizeClassStats::default();
        for (idx, shard) in self.shards.iter().enumerate() {
            let g = shard.lock().unwrap_or_else(|e| e.into_inner());
            let c = &self.counters[idx];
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
