//! Per-shard physical-slab storage (`SlabShard`, `ClassedSlab`, `DeferredDrops`) for
//! [`super::SizeClassSlabCache`] (`ADR-0122`).

use std::mem::size_of;
use std::sync::Arc;

use rizzdb_core::{
    FxMap, MemoryArbitrator, NUM_SIZE_CLASSES, SIZE_CLASS_BYTES, SLAB_NONE_IDX, Slab, SlabSlice,
    SlabSlotBitmap, size_class_for,
};

use crate::memtable::sync::{AtomicU64, Ordering};

use super::{SlabCacheKey, SlabEntryTag, SlabInsertSkip, SlabPinBacking};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct EntryId(pub(super) u32);

enum SlotLoc {
    Classed {
        slab_idx: u32,
        class: u8,
        slot_idx: u8,
        len: u32,
    },
    Large {
        data: Arc<Box<[u8]>>,
    },
}

struct EntryMeta {
    key: SlabCacheKey,
    tag: SlabEntryTag,
    loc: SlotLoc,
    prev: u32,
    next: u32,
    pin_count: u32,
    in_index: bool,
    evict_on_unpin: bool,
}

/// One physical 128 KiB slab formatted for a fixed size class, linked into O(1) intrusive free,
/// empty, and live lists (`ADR-0122`).
struct ClassedSlab {
    slab: Option<Arc<Slab>>,
    bitmap: SlabSlotBitmap,
    free_prev: u32,
    free_next: u32,
    in_free_list: bool,
    empty_prev: u32,
    empty_next: u32,
    in_empty_list: bool,
    live_prev: u32,
    live_next: u32,
}

impl ClassedSlab {
    fn new(raw: Slab, class: usize) -> Self {
        let bitmap = SlabSlotBitmap::new(class, raw.len());
        Self {
            slab: Some(Arc::new(raw)),
            bitmap,
            free_prev: SLAB_NONE_IDX,
            free_next: SLAB_NONE_IDX,
            in_free_list: false,
            empty_prev: SLAB_NONE_IDX,
            empty_next: SLAB_NONE_IDX,
            in_empty_list: false,
            live_prev: SLAB_NONE_IDX,
            live_next: SLAB_NONE_IDX,
        }
    }

    #[inline]
    fn write_slot(&mut self, entry_id: EntryId, payload: &[u8]) -> Option<u8> {
        debug_assert_eq!(
            self.bitmap.pin_count(),
            0,
            "cannot write into a pinned slab"
        );
        let slot_idx = self.bitmap.alloc_slot(entry_id.0)?;
        let off = self.bitmap.slot_offset(slot_idx);
        let slab = self
            .slab
            .as_mut()
            .and_then(Arc::get_mut)
            .expect("unpinned ClassedSlab must have unique Arc<Slab>");
        slab.as_mut_slice()[off..off + payload.len()].copy_from_slice(payload);
        Some(slot_idx)
    }

    #[inline]
    fn free_slot(&mut self, slot_idx: u8) {
        let off = self.bitmap.slot_offset(slot_idx);
        let slot_sz = self.bitmap.slot_bytes();
        let _ = self.bitmap.free_slot(slot_idx);
        #[cfg(debug_assertions)]
        if self.bitmap.pin_count() == 0
            && let Some(slab) = self.slab.as_mut().and_then(Arc::get_mut)
        {
            slab.as_mut_slice()[off..off + slot_sz].fill(0xFF);
        }
        #[cfg(not(debug_assertions))]
        let _ = (off, slot_sz);
    }

    #[inline]
    fn reformat(&mut self, class: usize) {
        debug_assert!(self.bitmap.is_empty_unpinned());
        let slab_len = {
            let slab = self
                .slab
                .as_mut()
                .and_then(Arc::get_mut)
                .expect("empty unpinned ClassedSlab must have unique Arc<Slab>");
            slab.debug_poison();
            slab.len()
        };
        self.bitmap.reformat(class, slab_len);
    }

    #[inline]
    fn slice(&self, slot_idx: u8, len: u32) -> &[u8] {
        let off = self.bitmap.slot_offset(slot_idx);
        let slab = self.slab.as_ref().expect("live ClassedSlab");
        &slab.as_slice()[off..off + len as usize]
    }

    #[inline]
    fn pinned_slice(&self, slot_idx: u8, len: u32) -> SlabSlice {
        let off = self.bitmap.slot_offset(slot_idx);
        let slab = Arc::clone(self.slab.as_ref().expect("live ClassedSlab"));
        SlabSlice::new(slab, off, len as usize)
    }
}

const INLINE_DEFERRED_SLABS: usize = 8;
const INLINE_DEFERRED_LARGE: usize = 8;

/// Deferred drops collected under a shard mutex and freed **after** releasing the lock
/// (unlock-before-free; `ADR-0122`). Stores up to 8 evicted physical slabs, 8 large buffers, and
/// an empty reset shard inline on the stack with zero heap allocations, falling back to fallible
/// `try_reserve` overflow vectors (and leaf-lock return on OS OOM) for bulk shrinks.
#[derive(Default)]
pub(super) struct DeferredDrops {
    inline_slabs: [Option<Slab>; INLINE_DEFERRED_SLABS],
    inline_slabs_len: usize,
    extra_slabs: Vec<Slab>,
    returned_slabs_inline_oom: bool,
    inline_large: [Option<Arc<Box<[u8]>>>; INLINE_DEFERRED_LARGE],
    inline_large_len: usize,
    extra_large: Vec<Arc<Box<[u8]>>>,
    empty_shards: [Option<SlabShard>; 2],
}

impl DeferredDrops {
    #[inline]
    pub(super) fn has_slabs(&self) -> bool {
        self.inline_slabs_len > 0 || !self.extra_slabs.is_empty() || self.returned_slabs_inline_oom
    }

    #[inline]
    fn push_slab(&mut self, slab: Slab, arb: &MemoryArbitrator) {
        if self.inline_slabs_len < INLINE_DEFERRED_SLABS {
            self.inline_slabs[self.inline_slabs_len] = Some(slab);
            self.inline_slabs_len += 1;
        } else if self.extra_slabs.try_reserve(1).is_ok() {
            self.extra_slabs.push(slab);
        } else {
            // `FreeSlabPool` and `MemoryArbitrator::state` are leaf mutexes strictly below
            // `SlabShard`, so hard OS OOM during >8-slab bulk eviction degrades safely without
            // aborting or leaking budget.
            arb.return_cache_slab(slab);
            self.returned_slabs_inline_oom = true;
        }
    }

    #[inline]
    fn push_large(&mut self, data: Arc<Box<[u8]>>) {
        if self.inline_large_len < INLINE_DEFERRED_LARGE {
            self.inline_large[self.inline_large_len] = Some(data);
            self.inline_large_len += 1;
        } else if self.extra_large.try_reserve(1).is_ok() {
            self.extra_large.push(data);
        } else {
            drop(data);
        }
    }

    #[inline]
    fn push_empty_shard(&mut self, shard: SlabShard) {
        if self.empty_shards[0].is_none() {
            self.empty_shards[0] = Some(shard);
        } else {
            let prev = self.empty_shards[1].replace(shard);
            drop(prev);
        }
    }

    pub(super) fn finish(mut self, arb: &MemoryArbitrator) {
        for idx in 0..self.inline_slabs_len {
            if let Some(slab) = self.inline_slabs[idx].take() {
                arb.return_cache_slab(slab);
            }
        }
        self.inline_slabs_len = 0;
        for slab in self.extra_slabs.drain(..) {
            arb.return_cache_slab(slab);
        }
        for idx in 0..self.inline_large_len {
            drop(self.inline_large[idx].take());
        }
        self.inline_large_len = 0;
        drop(core::mem::take(&mut self.extra_large));
        drop(self.empty_shards[0].take());
        drop(self.empty_shards[1].take());
    }
}

/// Internal outcome of one locked [`SlabShard::insert`] pass so physical slab claims from
/// `MemoryArbitrator` always run **outside** the shard mutex (zero OS allocation / page-fault
/// stalls under lock; `ADR-0122`).
pub(super) enum ShardInsertOutcome {
    Ok,
    NeedFreshSlab,
    Skip(SlabInsertSkip),
}

enum AllocClassedErr {
    NeedFreshSlab,
    Skip(SlabInsertSkip),
}

enum PreparedBacking {
    ExistingSlab { slab_idx: u32, class: usize },
    EmptySlab { slab_idx: u32, class: usize },
    FreshSlab { slab_idx: u32, class: usize },
    Large { data: Arc<Box<[u8]>> },
}

#[repr(align(64))]
#[derive(Default)]
pub(super) struct ShardCounters {
    pub(super) hits: AtomicU64,
    pub(super) misses: AtomicU64,
    pub(super) inserts: AtomicU64,
    pub(super) evictions: AtomicU64,
    pub(super) pinned_skips: AtomicU64,
    pub(super) slab_reformats: AtomicU64,
    pub(super) slabs_returned: AtomicU64,
    pub(super) resident_bytes: AtomicU64,
}

pub(super) struct SlabShard {
    arb: Arc<MemoryArbitrator>,
    max_inline_bytes: usize,
    pub(super) index: FxMap<SlabCacheKey, EntryId>,
    entries: Vec<Option<EntryMeta>>,
    free_entries: Vec<u32>,
    slabs: Vec<Option<ClassedSlab>>,
    free_slab_ids: Vec<u32>,
    live_slabs: usize,
    live_slab_head: u32,
    /// O(1) per-class free-slab heads (unpinned slabs with `live_count > 0 && has_free()`).
    class_free_head: [u32; NUM_SIZE_CLASSES],
    /// O(1) empty unpinned slab head (ready for instant cross-class reformat or return).
    empty_head: u32,
    lru_head: u32,
    lru_tail: u32,
    pub(super) live_payload_bytes: u64,
    pub(super) large_bytes: u64,
    pub(super) charged_meta_bytes: u64,
}

impl SlabShard {
    pub(super) fn new(arb: Arc<MemoryArbitrator>) -> Self {
        let max_inline_bytes = (arb.slab_bytes() / 2).min(SIZE_CLASS_BYTES[NUM_SIZE_CLASSES - 1]);
        Self {
            arb,
            max_inline_bytes,
            index: FxMap::default(),
            entries: Vec::new(),
            free_entries: Vec::new(),
            slabs: Vec::new(),
            free_slab_ids: Vec::new(),
            live_slabs: 0,
            live_slab_head: SLAB_NONE_IDX,
            class_free_head: [SLAB_NONE_IDX; NUM_SIZE_CLASSES],
            empty_head: SLAB_NONE_IDX,
            lru_head: SLAB_NONE_IDX,
            lru_tail: SLAB_NONE_IDX,
            live_payload_bytes: 0,
            large_bytes: 0,
            charged_meta_bytes: 0,
        }
    }

    #[inline]
    fn slab_bytes_u64(&self) -> u64 {
        self.arb.slab_bytes() as u64
    }

    #[inline]
    pub(super) fn large_tier_cap(shard_cap: u64, slab_bytes: u64) -> u64 {
        if shard_cap >= slab_bytes.saturating_mul(2) {
            shard_cap / 2
        } else {
            shard_cap
        }
    }

    fn compute_meta_bytes(&self) -> u64 {
        let map_bytes = self.index.capacity() * (size_of::<(SlabCacheKey, EntryId)>() + 2);
        let entries_bytes = self.entries.capacity() * size_of::<Option<EntryMeta>>();
        let free_e_bytes = self.free_entries.capacity() * size_of::<u32>();
        let slabs_bytes = self.slabs.capacity() * size_of::<Option<ClassedSlab>>();
        let free_s_bytes = self.free_slab_ids.capacity() * size_of::<u32>();
        (map_bytes + entries_bytes + free_e_bytes + slabs_bytes + free_s_bytes) as u64
    }

    fn sync_meta_charge(&mut self) -> Result<(), SlabInsertSkip> {
        let now = self.compute_meta_bytes();
        if now > self.charged_meta_bytes {
            let delta = now - self.charged_meta_bytes;
            self.arb
                .try_charge_cache_meta(delta)
                .map_err(|_| SlabInsertSkip::MetadataFull)?;
            self.charged_meta_bytes = now;
        } else if now < self.charged_meta_bytes {
            let delta = self.charged_meta_bytes - now;
            self.arb.release_cache_meta(delta);
            self.charged_meta_bytes = now;
        }
        Ok(())
    }

    fn try_reserve_metadata_containers(&mut self) -> Result<(), SlabInsertSkip> {
        if self.free_entries.is_empty() && self.entries.try_reserve(1).is_err() {
            return Err(SlabInsertSkip::MetadataFull);
        }
        let need_free_entries = (self.entries.len() + 1)
            .saturating_sub(self.free_entries.len())
            .max(128);
        let need_free_slabs = (self.slabs.len() + 1)
            .saturating_sub(self.free_slab_ids.len())
            .max(4);
        if self.free_entries.try_reserve(need_free_entries).is_err()
            || (self.free_slab_ids.is_empty() && self.slabs.try_reserve(1).is_err())
            || self.free_slab_ids.try_reserve(need_free_slabs).is_err()
            || self.index.try_reserve(1).is_err()
        {
            return Err(SlabInsertSkip::MetadataFull);
        }
        Ok(())
    }

    fn discard_uncharged_empty_metadata(&mut self, drops: &mut DeferredDrops) {
        if self.lru_head != SLAB_NONE_IDX || self.live_slabs != 0 {
            return;
        }
        debug_assert!(self.index.is_empty());
        if self.compute_meta_bytes() == 0 && self.charged_meta_bytes == 0 {
            return;
        }
        let meta = self.charged_meta_bytes;
        if meta > 0 {
            self.arb.release_cache_meta(meta);
            self.charged_meta_bytes = 0;
        }
        let fresh = SlabShard::new(Arc::clone(&self.arb));
        let old = std::mem::replace(self, fresh);
        drops.push_empty_shard(old);
    }

    /// Fallibly reserves all metadata containers for inserting one entry (plus 128 free-entry
    /// slots for future slab eviction) and pre-charges `cache_meta_bytes` before any infallible
    /// commit step mutates `entries` or `index`.
    fn try_reserve_and_charge_metadata(
        &mut self,
        allow_evict: bool,
        counters: &ShardCounters,
        drops: &mut DeferredDrops,
    ) -> Result<(), SlabInsertSkip> {
        if self.try_reserve_metadata_containers().is_err() {
            let _ = self.sync_meta_charge();
            self.discard_uncharged_empty_metadata(drops);
            return Err(SlabInsertSkip::MetadataFull);
        }
        if self.sync_meta_charge().is_ok() {
            return Ok(());
        }
        if allow_evict && self.resident_bytes() > 0 {
            let delta = self
                .compute_meta_bytes()
                .saturating_sub(self.charged_meta_bytes)
                .max(1);
            let target = self.resident_bytes().saturating_sub(delta);
            self.shrink_to_target(target, counters, drops);
            if self.try_reserve_metadata_containers().is_ok() && self.sync_meta_charge().is_ok() {
                return Ok(());
            }
        }
        let _ = self.sync_meta_charge();
        self.discard_uncharged_empty_metadata(drops);
        Err(SlabInsertSkip::MetadataFull)
    }

    /// When a shard has zero live entries and zero live slabs, releases oversized empty metadata
    /// table capacities into `drops` (unlock-before-free) so `cache_meta_bytes` drops to 0.
    fn reset_empty_metadata(&mut self, target_bytes: u64, drops: &mut DeferredDrops) {
        if self.lru_head != SLAB_NONE_IDX
            || self.live_slabs != 0
            || self.charged_meta_bytes <= target_bytes
        {
            return;
        }
        debug_assert!(self.index.is_empty());
        let meta = self.charged_meta_bytes;
        if meta > 0 {
            self.arb.release_cache_meta(meta);
            self.charged_meta_bytes = 0;
        }
        let fresh = SlabShard::new(Arc::clone(&self.arb));
        let old = std::mem::replace(self, fresh);
        drops.push_empty_shard(old);
    }

    #[inline]
    pub(super) fn data_slab_bytes(&self) -> u64 {
        (self.live_slabs as u64) * self.slab_bytes_u64()
    }

    #[inline]
    pub(super) fn resident_bytes(&self) -> u64 {
        self.data_slab_bytes()
            .saturating_add(self.charged_meta_bytes)
            .saturating_add(self.large_bytes)
    }

    // --- Intrusive slab list maintenance (O(1)) ---

    fn link_live_slab(&mut self, idx: u32) {
        let old = self.live_slab_head;
        {
            let s = self.slabs[idx as usize].as_mut().expect("live slab");
            s.live_prev = SLAB_NONE_IDX;
            s.live_next = old;
        }
        if old != SLAB_NONE_IDX {
            self.slabs[old as usize]
                .as_mut()
                .expect("live head")
                .live_prev = idx;
        }
        self.live_slab_head = idx;
        self.live_slabs += 1;
    }

    fn unlink_live_slab(&mut self, idx: u32) {
        let (prev, next) = {
            let s = self.slabs[idx as usize].as_mut().expect("live slab");
            let pair = (s.live_prev, s.live_next);
            s.live_prev = SLAB_NONE_IDX;
            s.live_next = SLAB_NONE_IDX;
            pair
        };
        if prev != SLAB_NONE_IDX {
            self.slabs[prev as usize]
                .as_mut()
                .expect("live prev")
                .live_next = next;
        } else {
            self.live_slab_head = next;
        }
        if next != SLAB_NONE_IDX {
            self.slabs[next as usize]
                .as_mut()
                .expect("live next")
                .live_prev = prev;
        }
        self.live_slabs -= 1;
    }

    fn link_class_free(&mut self, idx: u32) {
        let class = {
            let s = self.slabs[idx as usize].as_mut().expect("live slab");
            if s.in_free_list {
                return;
            }
            s.in_free_list = true;
            s.bitmap.class() as usize
        };
        let old = self.class_free_head[class];
        {
            let s = self.slabs[idx as usize].as_mut().expect("live slab");
            s.free_prev = SLAB_NONE_IDX;
            s.free_next = old;
        }
        if old != SLAB_NONE_IDX {
            self.slabs[old as usize]
                .as_mut()
                .expect("free head")
                .free_prev = idx;
        }
        self.class_free_head[class] = idx;
    }

    fn unlink_class_free(&mut self, idx: u32) {
        let (class, prev, next) = {
            let s = self.slabs[idx as usize].as_mut().expect("live slab");
            if !s.in_free_list {
                return;
            }
            s.in_free_list = false;
            let triple = (s.bitmap.class() as usize, s.free_prev, s.free_next);
            s.free_prev = SLAB_NONE_IDX;
            s.free_next = SLAB_NONE_IDX;
            triple
        };
        if prev != SLAB_NONE_IDX {
            self.slabs[prev as usize]
                .as_mut()
                .expect("free prev")
                .free_next = next;
        } else {
            self.class_free_head[class] = next;
        }
        if next != SLAB_NONE_IDX {
            self.slabs[next as usize]
                .as_mut()
                .expect("free next")
                .free_prev = prev;
        }
    }

    fn link_empty(&mut self, idx: u32) {
        {
            let s = self.slabs[idx as usize].as_mut().expect("live slab");
            if s.in_empty_list {
                return;
            }
            s.in_empty_list = true;
        }
        let old = self.empty_head;
        {
            let s = self.slabs[idx as usize].as_mut().expect("live slab");
            s.empty_prev = SLAB_NONE_IDX;
            s.empty_next = old;
        }
        if old != SLAB_NONE_IDX {
            self.slabs[old as usize]
                .as_mut()
                .expect("empty head")
                .empty_prev = idx;
        }
        self.empty_head = idx;
    }

    fn unlink_empty(&mut self, idx: u32) {
        let (prev, next) = {
            let s = self.slabs[idx as usize].as_mut().expect("live slab");
            if !s.in_empty_list {
                return;
            }
            s.in_empty_list = false;
            let pair = (s.empty_prev, s.empty_next);
            s.empty_prev = SLAB_NONE_IDX;
            s.empty_next = SLAB_NONE_IDX;
            pair
        };
        if prev != SLAB_NONE_IDX {
            self.slabs[prev as usize]
                .as_mut()
                .expect("empty prev")
                .empty_next = next;
        } else {
            self.empty_head = next;
        }
        if next != SLAB_NONE_IDX {
            self.slabs[next as usize]
                .as_mut()
                .expect("empty next")
                .empty_prev = prev;
        }
    }

    /// Single-authority synchronization of `class_free_head` and `empty_head` for `idx`.
    fn sync_slab_lists(&mut self, idx: u32) {
        let (want_empty, want_free) = {
            let s = self.slabs[idx as usize].as_ref().expect("live slab");
            let empty = s.bitmap.is_empty_unpinned();
            let free =
                s.bitmap.pin_count() == 0 && s.bitmap.live_count() > 0 && s.bitmap.has_free();
            (empty, free)
        };
        if want_empty {
            self.unlink_class_free(idx);
            self.link_empty(idx);
        } else if want_free {
            self.unlink_empty(idx);
            self.link_class_free(idx);
        } else {
            self.unlink_empty(idx);
            self.unlink_class_free(idx);
        }
    }

    fn insert_new_slab(&mut self, cs: ClassedSlab) -> u32 {
        let idx = if let Some(slot) = self.free_slab_ids.pop() {
            self.slabs[slot as usize] = Some(cs);
            slot
        } else {
            let slot = self.slabs.len() as u32;
            self.slabs.push(Some(cs));
            slot
        };
        self.link_live_slab(idx);
        self.sync_slab_lists(idx);
        idx
    }

    fn remove_empty_slab(&mut self, idx: u32, drops: &mut DeferredDrops) {
        self.unlink_class_free(idx);
        self.unlink_empty(idx);
        self.unlink_live_slab(idx);
        let mut cs = self.slabs[idx as usize].take().expect("live slab");
        debug_assert!(cs.bitmap.is_empty_unpinned());
        if let Some(arc) = cs.slab.take() {
            let raw = Arc::try_unwrap(arc).expect("unpinned slab must have unique Arc");
            drops.push_slab(raw, &self.arb);
        }
        self.free_slab_ids.push(idx);
    }

    // --- Intrusive entry LRU maintenance ---

    fn link_mru(&mut self, id: EntryId) {
        let idx = id.0;
        let old_tail = self.lru_tail;
        let slot = self.entries[idx as usize].as_mut().expect("live entry");
        slot.prev = old_tail;
        slot.next = SLAB_NONE_IDX;
        if old_tail != SLAB_NONE_IDX {
            self.entries[old_tail as usize]
                .as_mut()
                .expect("live lru tail")
                .next = idx;
        } else {
            self.lru_head = idx;
        }
        self.lru_tail = idx;
    }

    fn unlink_lru(&mut self, id: EntryId) {
        let idx = id.0;
        let (prev, next) = {
            let slot = self.entries[idx as usize].as_mut().expect("live entry");
            let pair = (slot.prev, slot.next);
            slot.prev = SLAB_NONE_IDX;
            slot.next = SLAB_NONE_IDX;
            pair
        };
        if prev != SLAB_NONE_IDX {
            self.entries[prev as usize]
                .as_mut()
                .expect("live lru prev")
                .next = next;
        } else {
            self.lru_head = next;
        }
        if next != SLAB_NONE_IDX {
            self.entries[next as usize]
                .as_mut()
                .expect("live lru next")
                .prev = prev;
        } else {
            self.lru_tail = prev;
        }
    }

    fn touch_mru(&mut self, id: EntryId) {
        if self.lru_tail == id.0 {
            return;
        }
        self.unlink_lru(id);
        self.link_mru(id);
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

    fn free_entry(&mut self, id: EntryId, drops: &mut DeferredDrops) {
        self.unlink_lru(id);
        let slot = self.entries[id.0 as usize].take().expect("live entry");
        debug_assert_eq!(slot.pin_count, 0);
        match slot.loc {
            SlotLoc::Classed {
                slab_idx,
                slot_idx,
                len,
                ..
            } => {
                self.live_payload_bytes -= u64::from(len);
                self.slabs[slab_idx as usize]
                    .as_mut()
                    .expect("live slab")
                    .free_slot(slot_idx);
                self.sync_slab_lists(slab_idx);
            }
            SlotLoc::Large { data } => {
                let sz = data.len() as u64;
                self.live_payload_bytes -= sz;
                self.large_bytes -= sz;
                drops.push_large(data);
                self.arb.release_cache_large(sz);
            }
        }
        self.free_entries.push(id.0);
    }

    /// Removes `id` from `index` (if still indexed) and either frees it immediately or marks it
    /// `evict_on_unpin` if actively pinned by readers.
    fn retire_entry(&mut self, id: EntryId, drops: &mut DeferredDrops) {
        let (key, in_index, pinned) = {
            let e = self.entries[id.0 as usize].as_ref().expect("live entry");
            (e.key, e.in_index, e.pin_count > 0)
        };
        if in_index {
            self.index.remove(&key);
            if let Some(e) = self.entries[id.0 as usize].as_mut() {
                e.in_index = false;
            }
        }
        if pinned {
            if let Some(e) = self.entries[id.0 as usize].as_mut() {
                e.evict_on_unpin = true;
            }
        } else {
            self.free_entry(id, drops);
        }
    }

    fn return_empty_slabs(&mut self, counters: &ShardCounters, drops: &mut DeferredDrops) -> u64 {
        let mut returned = 0u64;
        while self.empty_head != SLAB_NONE_IDX {
            let idx = self.empty_head;
            self.remove_empty_slab(idx, drops);
            returned += 1;
            counters.slabs_returned.fetch_add(1, Ordering::Relaxed);
        }
        returned
    }

    /// Evicts one whole unpinned slab chosen in LRU order (the slab holding the coldest unpinned
    /// inline entry, falling back to sparsest unpinned slab) so hot slabs are preserved and a full
    /// 128 KiB physical slab is reclaimed in O(slots) with zero byte copies.
    fn evict_one_unpinned_slab(
        &mut self,
        counters: &ShardCounters,
        drops: &mut DeferredDrops,
    ) -> Option<u32> {
        let mut victim: Option<u32> = None;
        let mut cur = self.lru_head;
        let mut steps = 0usize;
        while cur != SLAB_NONE_IDX && steps < 256 {
            steps += 1;
            let e = self.entries[cur as usize].as_ref().expect("live entry");
            if let SlotLoc::Classed { slab_idx, .. } = e.loc
                && self.slabs[slab_idx as usize]
                    .as_ref()
                    .expect("live slab")
                    .bitmap
                    .pin_count()
                    == 0
            {
                victim = Some(slab_idx);
                break;
            }
            cur = e.next;
        }
        if victim.is_none() {
            let mut best_bytes = usize::MAX;
            let mut s_cur = self.live_slab_head;
            while s_cur != SLAB_NONE_IDX {
                let s = self.slabs[s_cur as usize].as_ref().expect("live slab");
                if s.bitmap.pin_count() == 0 {
                    let live_bytes = s.bitmap.live_slot_bytes();
                    if victim.is_none() || live_bytes < best_bytes {
                        victim = Some(s_cur);
                        best_bytes = live_bytes;
                    }
                }
                s_cur = s.live_next;
            }
        }
        let slab_idx = victim?;
        let (occupants, total) = {
            let s = self.slabs[slab_idx as usize].as_ref().expect("live slab");
            (s.bitmap.occupants(), s.bitmap.slots_total() as usize)
        };
        for &eid in &occupants[..total] {
            if eid != SLAB_NONE_IDX {
                self.retire_entry(EntryId(eid), drops);
                counters.evictions.fetch_add(1, Ordering::Relaxed);
            }
        }
        debug_assert!(
            self.slabs[slab_idx as usize]
                .as_ref()
                .expect("live slab")
                .bitmap
                .is_empty_unpinned()
        );
        Some(slab_idx)
    }

    fn evict_coldest_large(
        &mut self,
        target_large: u64,
        counters: &ShardCounters,
        drops: &mut DeferredDrops,
    ) {
        let mut cur = self.lru_head;
        while self.large_bytes > target_large && cur != SLAB_NONE_IDX {
            let id = EntryId(cur);
            let (next, evictable_large) = {
                let e = self.entries[cur as usize].as_ref().expect("live entry");
                (
                    e.next,
                    e.pin_count == 0 && matches!(e.loc, SlotLoc::Large { .. }),
                )
            };
            cur = next;
            if evictable_large {
                self.retire_entry(id, drops);
                counters.evictions.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Shrinks this shard down to `target_bytes`: returns empty slabs in O(1) each, evicts
    /// coldest unpinned `Large` entries or whole unpinned slabs with zero compaction copies,
    /// retires remaining pinned entries when `target_bytes == 0` so disabled caches cannot be
    /// re-pinned, and resets empty metadata tables into `drops` (unlock-before-free).
    pub(super) fn shrink_to_target(
        &mut self,
        target_bytes: u64,
        counters: &ShardCounters,
        drops: &mut DeferredDrops,
    ) {
        let mut cursor = self.lru_head;
        while self.resident_bytes() > target_bytes {
            if self.return_empty_slabs(counters, drops) > 0 {
                let _ = self.sync_meta_charge();
                continue;
            }
            let mut freed_something = false;
            while cursor != SLAB_NONE_IDX {
                let id = EntryId(cursor);
                let (next, pinned, inline_slab) = {
                    let slot = self.entries[cursor as usize].as_ref().expect("live entry");
                    let sl = match slot.loc {
                        SlotLoc::Classed { slab_idx, .. } => Some(slab_idx),
                        SlotLoc::Large { .. } => None,
                    };
                    (slot.next, slot.pin_count > 0, sl)
                };
                cursor = next;
                if pinned {
                    counters.pinned_skips.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                match inline_slab {
                    None => {
                        self.retire_entry(id, drops);
                        counters.evictions.fetch_add(1, Ordering::Relaxed);
                        freed_something = true;
                        break;
                    }
                    Some(s_idx)
                        if self.slabs[s_idx as usize]
                            .as_ref()
                            .expect("live slab")
                            .bitmap
                            .pin_count()
                            == 0 =>
                    {
                        let (occupants, total) = {
                            let s = self.slabs[s_idx as usize].as_ref().expect("live slab");
                            (s.bitmap.occupants(), s.bitmap.slots_total() as usize)
                        };
                        for &eid in &occupants[..total] {
                            if eid != SLAB_NONE_IDX {
                                self.retire_entry(EntryId(eid), drops);
                                counters.evictions.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        self.remove_empty_slab(s_idx, drops);
                        counters.slabs_returned.fetch_add(1, Ordering::Relaxed);
                        cursor = self.lru_head;
                        freed_something = true;
                        break;
                    }
                    Some(_) => {
                        // Slab is pinned by another entry -> evict just this unpinned entry.
                        self.retire_entry(id, drops);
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
        // When disabling a shard (`target_bytes == 0`), retire any remaining indexed pinned entries
        // so new readers cannot indefinitely re-pin them and each frees on unpin.
        if target_bytes == 0 {
            let mut cur = self.lru_head;
            while cur != SLAB_NONE_IDX {
                let id = EntryId(cur);
                let (next, in_index) = {
                    let e = self.entries[cur as usize].as_ref().expect("live entry");
                    (e.next, e.in_index)
                };
                cur = next;
                if in_index {
                    self.retire_entry(id, drops);
                }
            }
        }
        self.reset_empty_metadata(target_bytes, drops);
    }

    /// O(1) steady-state inline allocation with zero linear slab scans, zero compaction copies,
    /// and zero `MemoryArbitrator::try_claim_cache_slab` calls under the shard lock:
    /// 1. Peek `class_free_head[class]` (O(1) unpinned partial slab of `class`).
    /// 2. Peek `empty_head` (O(1) instant cross-class reformat).
    /// 3. Consume a caller-provided `fresh_slab` (or request one via `NeedFreshSlab` when under
    ///    `shard_cap` and `!claim_failed`).
    /// 4. Bounded LRU scan (`<= 128` entries): evict coldest unpinned `Large` entry or coldest
    ///    unpinned entry of the SAME `class` (whose slab is unpinned) for O(1) slot reuse.
    /// 5. Phase shift: evict coldest unpinned slab from any class and reformat in place.
    /// 6. Last resort: shrink shard and consume/request a fresh slab strictly within `shard_cap`.
    ///
    /// Stage B (inline size-class backing): locates or prepares an unpinned slab formatted for
    /// `class` (or ready to reformat) with at least one free slot **without** allocating an
    /// `EntryId` yet, so any `shrink_to_target` -> `reset_empty_metadata` inside eviction resets
    /// metadata cleanly before post-eviction metadata reservation and final `EntryId` commit.
    #[allow(clippy::too_many_arguments)]
    fn prepare_classed_backing(
        &mut self,
        class: usize,
        fresh_slab: &mut Option<Slab>,
        claim_failed: bool,
        shard_cap: u64,
        counters: &ShardCounters,
        drops: &mut DeferredDrops,
    ) -> Result<PreparedBacking, AllocClassedErr> {
        let class_u8 = class as u8;
        let before_evict = self.resident_bytes();

        // 1. O(1) partial unpinned slab of the exact same size class.
        let free_idx = self.class_free_head[class];
        if free_idx != SLAB_NONE_IDX {
            return Ok(PreparedBacking::ExistingSlab {
                slab_idx: free_idx,
                class,
            });
        }

        // 2. O(1) already-empty unpinned slab -> instant cross-class reformat at commit.
        let empty_idx = self.empty_head;
        if empty_idx != SLAB_NONE_IDX {
            return Ok(PreparedBacking::EmptySlab {
                slab_idx: empty_idx,
                class,
            });
        }

        // 3. Install caller-claimed 128 KiB slab (or ask caller to claim outside shard lock) if
        //    under `shard_cap`.
        let slab_sz = self.slab_bytes_u64();
        if self.resident_bytes().saturating_add(slab_sz) <= shard_cap {
            if fresh_slab.is_some() {
                let need_free = (self.slabs.len() + 1).saturating_sub(self.free_slab_ids.len());
                if (self.free_slab_ids.is_empty() && self.slabs.try_reserve(1).is_err())
                    || self.free_slab_ids.try_reserve(need_free).is_err()
                {
                    return Err(AllocClassedErr::Skip(SlabInsertSkip::MetadataFull));
                }
                let raw = fresh_slab.take().expect("checked is_some");
                let idx = self.insert_new_slab(ClassedSlab::new(raw, class));
                return Ok(PreparedBacking::FreshSlab {
                    slab_idx: idx,
                    class,
                });
            }
            if !claim_failed {
                return Err(AllocClassedErr::NeedFreshSlab);
            }
        }

        // 4. Bounded LRU head scan: reclaim from Large tier or reuse a cold same-class slot.
        let mut cursor = self.lru_head;
        let mut scan_steps = 0usize;
        while cursor != SLAB_NONE_IDX && scan_steps < 128 {
            scan_steps += 1;
            let id = EntryId(cursor);
            let (next, pinned, same_class_slab, is_large) = {
                let e = self.entries[cursor as usize].as_ref().expect("live entry");
                match e.loc {
                    SlotLoc::Classed {
                        slab_idx, class: c, ..
                    } if c == class_u8 => {
                        let slab_unpinned = self.slabs[slab_idx as usize]
                            .as_ref()
                            .expect("live slab")
                            .bitmap
                            .pin_count()
                            == 0;
                        (
                            e.next,
                            e.pin_count > 0 || !slab_unpinned,
                            slab_unpinned.then_some(slab_idx),
                            false,
                        )
                    }
                    SlotLoc::Large { .. } => (e.next, e.pin_count > 0, None, true),
                    SlotLoc::Classed { .. } => (e.next, e.pin_count > 0, None, false),
                }
            };
            cursor = next;
            if pinned {
                counters.pinned_skips.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if let Some(s_idx) = same_class_slab {
                self.retire_entry(id, drops);
                counters.evictions.fetch_add(1, Ordering::Relaxed);
                let is_empty = self.slabs[s_idx as usize]
                    .as_ref()
                    .expect("live slab")
                    .bitmap
                    .is_empty_unpinned();
                return Ok(if is_empty {
                    PreparedBacking::EmptySlab {
                        slab_idx: s_idx,
                        class,
                    }
                } else {
                    PreparedBacking::ExistingSlab {
                        slab_idx: s_idx,
                        class,
                    }
                });
            }
            if is_large {
                self.retire_entry(id, drops);
                counters.evictions.fetch_add(1, Ordering::Relaxed);
                if self.resident_bytes().saturating_add(slab_sz) <= shard_cap {
                    if fresh_slab.is_some() {
                        let need_free =
                            (self.slabs.len() + 1).saturating_sub(self.free_slab_ids.len());
                        if (self.free_slab_ids.is_empty() && self.slabs.try_reserve(1).is_err())
                            || self.free_slab_ids.try_reserve(need_free).is_err()
                        {
                            return Err(AllocClassedErr::Skip(SlabInsertSkip::MetadataFull));
                        }
                        let raw = fresh_slab.take().expect("checked is_some");
                        let idx = self.insert_new_slab(ClassedSlab::new(raw, class));
                        return Ok(PreparedBacking::FreshSlab {
                            slab_idx: idx,
                            class,
                        });
                    }
                    if !claim_failed || self.resident_bytes() < before_evict {
                        return Err(AllocClassedErr::NeedFreshSlab);
                    }
                }
            }
        }

        // 5. Phase shift: evict coldest unpinned slab from another class and reformat at commit.
        if let Some(s_idx) = self.evict_one_unpinned_slab(counters, drops) {
            self.sync_slab_lists(s_idx);
            return Ok(PreparedBacking::EmptySlab {
                slab_idx: s_idx,
                class,
            });
        }

        // 6. Last resort: shrink large objects / other slabs (which may invoke
        //    `reset_empty_metadata`!) and install or request a fresh slab within `shard_cap`.
        if slab_sz > shard_cap {
            return Err(AllocClassedErr::Skip(SlabInsertSkip::TooLargeForShard));
        }
        self.shrink_to_target(shard_cap - slab_sz, counters, drops);
        if self.resident_bytes().saturating_add(slab_sz) <= shard_cap {
            if fresh_slab.is_some() {
                let need_free = (self.slabs.len() + 1).saturating_sub(self.free_slab_ids.len());
                if (self.free_slab_ids.is_empty() && self.slabs.try_reserve(1).is_err())
                    || self.free_slab_ids.try_reserve(need_free).is_err()
                {
                    return Err(AllocClassedErr::Skip(SlabInsertSkip::MetadataFull));
                }
                let raw = fresh_slab.take().expect("checked is_some");
                let idx = self.insert_new_slab(ClassedSlab::new(raw, class));
                return Ok(PreparedBacking::FreshSlab {
                    slab_idx: idx,
                    class,
                });
            }
            if !claim_failed || self.resident_bytes() < before_evict {
                return Err(AllocClassedErr::NeedFreshSlab);
            }
        }

        Err(AllocClassedErr::Skip(SlabInsertSkip::BudgetFull))
    }

    /// Stage B (Large-tier backing): evicts/shrinks within `large_cap` and `shard_cap`, claims
    /// `cache_large` budget from `MemoryArbitrator`, and acquires the pre-allocated `Arc<Box<[u8]>>`
    /// before any `EntryId` is allocated.
    fn prepare_large_backing(
        &mut self,
        needed: u64,
        large_payload: &mut Option<Arc<Box<[u8]>>>,
        shard_cap: u64,
        counters: &ShardCounters,
        drops: &mut DeferredDrops,
    ) -> Result<PreparedBacking, SlabInsertSkip> {
        let large_cap = Self::large_tier_cap(shard_cap, self.slab_bytes_u64());
        if needed > large_cap {
            return Err(SlabInsertSkip::TooLargeForShard);
        }
        if self.large_bytes.saturating_add(needed) > large_cap {
            self.evict_coldest_large(large_cap - needed, counters, drops);
        }
        let target = shard_cap - needed;
        if self.resident_bytes().saturating_add(needed) > shard_cap {
            self.shrink_to_target(target, counters, drops);
        }
        if self.large_bytes.saturating_add(needed) > large_cap
            || self.resident_bytes().saturating_add(needed) > shard_cap
        {
            return Err(SlabInsertSkip::BudgetFull);
        }
        if self.arb.try_claim_cache_large(needed).is_err() {
            // Evict local slabs below current resident bytes so the caller can flush `drops`
            // and retry once if physical slabs were freed into `drops`.
            let local_target = self.resident_bytes().saturating_sub(needed);
            self.shrink_to_target(local_target, counters, drops);
            if self.arb.try_claim_cache_large(needed).is_err() {
                return Err(SlabInsertSkip::BudgetFull);
            }
        }
        let Some(data) = large_payload.take() else {
            self.arb.release_cache_large(needed);
            return Err(SlabInsertSkip::MetadataFull);
        };
        Ok(PreparedBacking::Large { data })
    }

    fn rollback_prepared_backing(
        &mut self,
        prepared: PreparedBacking,
        large_payload: &mut Option<Arc<Box<[u8]>>>,
        drops: &mut DeferredDrops,
    ) {
        match prepared {
            PreparedBacking::FreshSlab { slab_idx, .. } => {
                self.remove_empty_slab(slab_idx, drops);
            }
            PreparedBacking::ExistingSlab { slab_idx, .. }
            | PreparedBacking::EmptySlab { slab_idx, .. } => {
                self.sync_slab_lists(slab_idx);
            }
            PreparedBacking::Large { data } => {
                let sz = data.len() as u64;
                self.arb.release_cache_large(sz);
                *large_payload = Some(data);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn insert(
        &mut self,
        key: SlabCacheKey,
        tag: SlabEntryTag,
        payload: &[u8],
        large_payload: &mut Option<Arc<Box<[u8]>>>,
        fresh_slab: &mut Option<Slab>,
        claim_failed: bool,
        shard_cap: u64,
        counters: &ShardCounters,
        drops: &mut DeferredDrops,
    ) -> ShardInsertOutcome {
        if payload.is_empty() {
            return ShardInsertOutcome::Skip(SlabInsertSkip::EmptyPayload);
        }
        let needed = payload.len() as u64;
        if needed > shard_cap {
            return ShardInsertOutcome::Skip(SlabInsertSkip::TooLargeForShard);
        }

        // Stage A: Fallibly reserve and charge baseline metadata (allowing eviction if full),
        // retire any overwritten entry for `key`, and enforce `shard_cap`.
        if let Err(skip) = self.try_reserve_and_charge_metadata(true, counters, drops) {
            return ShardInsertOutcome::Skip(skip);
        }
        if let Some(&old_id) = self.index.get(&key) {
            self.retire_entry(old_id, drops);
        }
        if self.resident_bytes() > shard_cap {
            self.shrink_to_target(shard_cap, counters, drops);
        }

        // Stage B: Acquire physical backing (`PreparedBacking`) WITHOUT allocating any `EntryId`.
        // All `shrink_to_target` / `reset_empty_metadata` calls execute inside this stage.
        let prepared = if let Some(class) = size_class_for(payload.len(), self.max_inline_bytes) {
            match self.prepare_classed_backing(
                class,
                fresh_slab,
                claim_failed,
                shard_cap,
                counters,
                drops,
            ) {
                Ok(p) => p,
                Err(AllocClassedErr::NeedFreshSlab) => {
                    return ShardInsertOutcome::NeedFreshSlab;
                }
                Err(AllocClassedErr::Skip(skip)) => {
                    let _ = self.sync_meta_charge();
                    self.discard_uncharged_empty_metadata(drops);
                    return ShardInsertOutcome::Skip(skip);
                }
            }
        } else {
            match self.prepare_large_backing(needed, large_payload, shard_cap, counters, drops) {
                Ok(p) => p,
                Err(skip) => {
                    let _ = self.sync_meta_charge();
                    self.discard_uncharged_empty_metadata(drops);
                    return ShardInsertOutcome::Skip(skip);
                }
            }
        };

        // Stage C: Re-verify metadata container capacities and `sync_meta_charge()` AFTER all
        // backing-preparation evictions / `reset_empty_metadata` resets (`allow_evict = false` so
        // `prepared` cannot be evicted). On failure, roll back `prepared` without touching
        // `entries` or `index`.
        if let Err(skip) = self.try_reserve_and_charge_metadata(false, counters, drops) {
            self.rollback_prepared_backing(prepared, large_payload, drops);
            let _ = self.sync_meta_charge();
            self.discard_uncharged_empty_metadata(drops);
            return ShardInsertOutcome::Skip(skip);
        }

        // Stage D: Infallible commit. All backing slots, metadata capacities, and byte charges are
        // already reserved; no eviction or fallible call occurs below.
        let id = self.alloc_entry_id();
        let loc = match prepared {
            PreparedBacking::ExistingSlab { slab_idx, class }
            | PreparedBacking::FreshSlab { slab_idx, class } => {
                let slot_idx = self.slabs[slab_idx as usize]
                    .as_mut()
                    .expect("prepared slab must be live")
                    .write_slot(id, payload)
                    .expect("prepared slab must have a free slot");
                self.sync_slab_lists(slab_idx);
                SlotLoc::Classed {
                    slab_idx,
                    class: class as u8,
                    slot_idx,
                    len: payload.len() as u32,
                }
            }
            PreparedBacking::EmptySlab { slab_idx, class } => {
                self.unlink_empty(slab_idx);
                let slot_idx = {
                    let s = self.slabs[slab_idx as usize]
                        .as_mut()
                        .expect("prepared empty slab must be live");
                    if usize::from(s.bitmap.class()) != class {
                        s.reformat(class);
                        counters.slab_reformats.fetch_add(1, Ordering::Relaxed);
                    }
                    s.write_slot(id, payload)
                        .expect("empty slab must have a free slot")
                };
                self.sync_slab_lists(slab_idx);
                SlotLoc::Classed {
                    slab_idx,
                    class: class as u8,
                    slot_idx,
                    len: payload.len() as u32,
                }
            }
            PreparedBacking::Large { data } => {
                self.large_bytes += needed;
                SlotLoc::Large { data }
            }
        };

        self.live_payload_bytes += needed;
        self.entries[id.0 as usize] = Some(EntryMeta {
            key,
            tag,
            loc,
            prev: SLAB_NONE_IDX,
            next: SLAB_NONE_IDX,
            pin_count: 0,
            in_index: true,
            evict_on_unpin: false,
        });
        self.index.insert(key, id);
        self.link_mru(id);
        debug_assert_eq!(self.compute_meta_bytes(), self.charged_meta_bytes);

        counters.inserts.fetch_add(1, Ordering::Relaxed);
        ShardInsertOutcome::Ok
    }

    pub(super) fn get_with<R>(
        &mut self,
        key: SlabCacheKey,
        counters: &ShardCounters,
        f: impl FnOnce(SlabEntryTag, &[u8]) -> R,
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
            SlotLoc::Classed {
                slab_idx,
                slot_idx,
                len,
                ..
            } => {
                let s = self.slabs[*slab_idx as usize].as_ref().expect("live slab");
                Some(f(tag, s.slice(*slot_idx, *len)))
            }
            SlotLoc::Large { data } => Some(f(tag, data.as_ref())),
        }
    }

    pub(super) fn pin_entry(
        &mut self,
        key: SlabCacheKey,
        counters: &ShardCounters,
        promote: bool,
    ) -> Option<(EntryId, SlabEntryTag, SlabPinBacking)> {
        let id = match self.index.get(&key).copied() {
            Some(id) => {
                if promote {
                    counters.hits.fetch_add(1, Ordering::Relaxed);
                }
                id
            }
            None => {
                if promote {
                    counters.misses.fetch_add(1, Ordering::Relaxed);
                }
                return None;
            }
        };
        if promote {
            self.touch_mru(id);
        }
        let (tag, backing, pinned_slab_idx) = {
            let slot = self.entries[id.0 as usize].as_mut().expect("live entry");
            slot.pin_count = slot.pin_count.checked_add(1).expect("entry pin overflow");
            match &slot.loc {
                SlotLoc::Classed {
                    slab_idx,
                    slot_idx,
                    len,
                    ..
                } => {
                    let s = self.slabs[*slab_idx as usize].as_mut().expect("live slab");
                    s.bitmap.pin();
                    let slice = s.pinned_slice(*slot_idx, *len);
                    (slot.tag, SlabPinBacking::Slab(slice), Some(*slab_idx))
                }
                SlotLoc::Large { data } => {
                    (slot.tag, SlabPinBacking::Large(Arc::clone(data)), None)
                }
            }
        };
        if let Some(s_idx) = pinned_slab_idx {
            self.sync_slab_lists(s_idx);
        }
        Some((id, tag, backing))
    }

    pub(super) fn unpin_entry(
        &mut self,
        id: EntryId,
        shard_cap: u64,
        counters: &ShardCounters,
        drops: &mut DeferredDrops,
    ) {
        let (evict_now, slab_to_sync) = {
            let Some(slot) = self.entries[id.0 as usize].as_mut() else {
                return;
            };
            debug_assert!(slot.pin_count > 0);
            slot.pin_count -= 1;
            let slab_idx = match slot.loc {
                SlotLoc::Classed { slab_idx, .. } => {
                    self.slabs[slab_idx as usize]
                        .as_mut()
                        .expect("live slab")
                        .bitmap
                        .unpin();
                    Some(slab_idx)
                }
                SlotLoc::Large { .. } => None,
            };
            (slot.pin_count == 0 && slot.evict_on_unpin, slab_idx)
        };
        if let Some(s_idx) = slab_to_sync {
            self.sync_slab_lists(s_idx);
        }
        if evict_now {
            self.free_entry(id, drops);
            let _ = self.sync_meta_charge();
        }
        if self.resident_bytes() > shard_cap {
            self.shrink_to_target(shard_cap, counters, drops);
        }
        self.reset_empty_metadata(shard_cap, drops);
    }

    pub(super) fn remove_key(&mut self, key: SlabCacheKey, drops: &mut DeferredDrops) -> bool {
        let Some(&id) = self.index.get(&key) else {
            return false;
        };
        self.retire_entry(id, drops);
        let _ = self.sync_meta_charge();
        true
    }

    pub(super) fn evict_namespace(
        &mut self,
        namespace: u64,
        counters: &ShardCounters,
        drops: &mut DeferredDrops,
    ) -> u64 {
        let mut removed = 0u64;
        let mut cur = self.lru_head;
        while cur != SLAB_NONE_IDX {
            let id = EntryId(cur);
            let (next, matches) = {
                let e = self.entries[cur as usize].as_ref().expect("live entry");
                (e.next, e.in_index && e.key.namespace == namespace)
            };
            cur = next;
            if matches {
                self.retire_entry(id, drops);
                removed += 1;
            }
        }
        if removed > 0 {
            self.return_empty_slabs(counters, drops);
            let _ = self.sync_meta_charge();
            self.reset_empty_metadata(0, drops);
        }
        removed
    }
}

impl Drop for SlabShard {
    fn drop(&mut self) {
        let mut drops = DeferredDrops::default();
        for slot in self.entries.drain(..).flatten() {
            if let SlotLoc::Large { data } = slot.loc {
                self.arb.release_cache_large(data.len() as u64);
                drops.push_large(data);
            }
        }
        for mut cs in self.slabs.drain(..).flatten() {
            if let Some(arc) = cs.slab.take()
                && let Ok(raw) = Arc::try_unwrap(arc)
            {
                drops.push_slab(raw, &self.arb);
            }
        }
        if self.charged_meta_bytes > 0 {
            self.arb.release_cache_meta(self.charged_meta_bytes);
            self.charged_meta_bytes = 0;
        }
        drops.finish(&self.arb);
    }
}
