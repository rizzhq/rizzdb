//! The block cache: a sharded LRU with byte charges.
//!
//! Decoded data blocks keyed by `(file id, block offset)`, in 16 shards, each a `Mutex` over a
//! map and an LRU order by tick. The capacity in bytes is split evenly across the shards; a
//! block's charge is its decoded heap bytes, computed at decode from the real sizes. `get` and
//! `insert` hold one shard for O(1). Eviction drops the cache's `Arc`: a reader
//! holding the block keeps it. Data blocks, column chunks, custom segment blocks (ADR-0083), and
//! run metadata (block index, Bloom filter, format-2 group directory; ADR-0014) share the same
//! sharded LRU and byte budget; a retired file's entries are evicted in memory when its handle
//! drops (`evict_all_of_file`). The commit section never takes a shard lock (it does not read),
//! so shards are untimed leaves outside ADR-0019.
//!
//! **Growing charges.** A lazy entries block is charged what it holds ([`Block::charge`]): its
//! raw bytes and framing at insert, plus each value's heap at its first decode, so its charge
//! only grows. A shard counts every block at the charge it recorded for it (`bytes` is the sum of
//! those). It reconciles a block, raising the recorded charge to the current one, on every `get`
//! of it and on `insert`, then evicts least recently used blocks until it is within its capacity
//! again. Invariants:
//! - after every `get` and `insert` a shard's `bytes` is at most its capacity;
//! - eviction and removal subtract exactly the recorded charge, so `bytes` stays the sum of
//!   the recorded charges;
//! - between reconciliations the real heap of a shard's blocks may exceed `bytes` by the
//!   values decoded in them since their last reconciliation: at most, per block, the heap of
//!   all its values (the full charge of an eagerly decoded block minus the lazy base), and in
//!   practice the values a reader decoded after its `get` (a point read: one).
//!
//! **Chunks.** A format-2 run's chunks are cached encoded and checked ([`CheckedChunk`]), keyed
//! by `(file id, group offset, part)` with `part = 1 + chunk index` (an entries block is part 0).
//! A chunk's charge is fixed at insert ([`CheckedChunk::charge`]). A group's parts spread over
//! the shards (the shard is chosen by the whole key). Nothing decoded is held: a point read
//! decodes the values it hands out.

use std::sync::Arc;

use rizzdb_log::files::FileId;

use crate::group::CheckedChunk;
use crate::memtable::sync::{AtomicU64, Mutex, MutexGuard, Ordering, lock};
use crate::run::Block;
use crate::slab_cache::{
    LruIndex, SizeClassSlabCache, SlabCacheKey, SlabEntryTag, SlabInsertSkip, SlabPin,
};

/// Shards of a cache.
pub const SHARDS: usize = 16;

/// The charge of a block: its decoded heap bytes ([`Block::charge`]).
pub fn charge(block: &Block) -> u64 {
    block.charge()
}

/// `(file id, block or group offset, part)`: part 0 is an entries block, `1 + c` chunk `c` of a
/// group.
type Key = (FileId, u64, u32);

/// A cached entry: an entries block (its charge may grow), a checked chunk (fixed), a custom
/// decoded segment block (fixed charge, e.g. derived index segment blocks, ADR-0083), or run
/// metadata (block index, Bloom filter, format-2 group directory; ADR-0014).
#[derive(Clone)]
enum Entry {
    Block(Arc<Block>),
    Chunk(Arc<CheckedChunk>),
    Custom {
        value: Arc<dyn std::any::Any + Send + Sync>,
        charge: u64,
    },
    Meta {
        value: Arc<dyn std::any::Any + Send + Sync>,
        charge: u64,
    },
}

impl std::fmt::Debug for Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Entry::Block(b) => f.debug_tuple("Block").field(b).finish(),
            Entry::Chunk(c) => f.debug_tuple("Chunk").field(c).finish(),
            Entry::Custom { charge, .. } => {
                f.debug_struct("Custom").field("charge", charge).finish()
            }
            Entry::Meta { charge, .. } => f.debug_struct("Meta").field("charge", charge).finish(),
        }
    }
}

/// `ArcInner` strong + weak atomic reference-count header bytes (`2 * size_of::<usize>()`).
const ARC_CONTROL_BLOCK_BYTES: u64 = (2 * std::mem::size_of::<usize>()) as u64;

impl Entry {
    fn charge(&self) -> u64 {
        match self {
            Entry::Block(b) => charge(b),
            Entry::Chunk(c) => c.charge(),
            Entry::Custom { charge, .. } | Entry::Meta { charge, .. } => *charge,
        }
    }

    /// `Arc` control-block bytes not already folded into [`Self::charge`] (`Block::charge`
    /// already includes its 16-byte `Arc` header).
    #[inline]
    fn arc_overhead(&self) -> u64 {
        match self {
            Entry::Block(_) => 0,
            Entry::Chunk(_) | Entry::Custom { .. } | Entry::Meta { .. } => ARC_CONTROL_BLOCK_BYTES,
        }
    }

    #[inline]
    fn is_meta(&self) -> bool {
        matches!(self, Entry::Meta { .. })
    }
}

/// Per-shard wrapper over the shared O(1) intrusive [`LruIndex`] tracking metadata subtotals and
/// container/`Arc` heap overhead (`ADR-0113`, `ADR-0122`).
#[derive(Default)]
struct Shard {
    lru: LruIndex<Key, Entry>,
    meta_bytes: u64,
    meta_entries: u64,
    arc_overhead_bytes: u64,
}

impl Shard {
    #[inline]
    fn bytes(&self) -> u64 {
        self.lru.bytes()
    }

    /// Backing `LruIndex` container heap + per-entry `Arc` control-block overhead not counted in
    /// payload [`Self::bytes`].
    #[inline]
    fn overhead_bytes(&self) -> u64 {
        self.lru
            .container_heap_bytes()
            .saturating_add(self.arc_overhead_bytes)
    }

    /// Total live heap bytes (`payload + LruIndex containers + Arc headers`) reported to
    /// `MemoryClass::Cache`.
    #[inline]
    fn memory_bytes(&self) -> u64 {
        self.lru.bytes().saturating_add(self.overhead_bytes())
    }

    #[inline]
    fn len(&self) -> usize {
        self.lru.len()
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.lru.is_empty()
    }

    #[inline]
    fn existing_entry_cost(&self, key: &Key) -> Option<u64> {
        let (entry, charged) = self.lru.peek_with_charge(key)?;
        Some(charged.saturating_add(entry.arc_overhead()))
    }

    /// Makes `key` the most recently used and reconciles its charge (it may have grown).
    fn touch(&mut self, key: Key) -> Option<Entry> {
        let mut meta_delta = 0u64;
        let found = self.lru.touch_with(&key, |entry, old_charged| {
            let now = entry.charge();
            debug_assert!(now >= old_charged, "a block's charge never shrinks");
            if entry.is_meta() {
                meta_delta = now - old_charged;
            }
            (now, entry.clone())
        });
        self.meta_bytes += meta_delta;
        found
    }

    fn peek(&self, key: &Key) -> Option<Entry> {
        self.lru.peek(key).cloned()
    }

    fn reconcile_tail(&mut self) {
        if let Some(meta_delta) = self.lru.reconcile_tail(|entry, old_charged| {
            let now = entry.charge();
            debug_assert!(now >= old_charged, "a block's charge never shrinks");
            let delta = if entry.is_meta() {
                now - old_charged
            } else {
                0
            };
            (now, delta)
        }) {
            self.meta_bytes += meta_delta;
        }
    }

    fn insert(&mut self, key: Key, entry: Entry, charged: u64) -> Option<Entry> {
        let is_meta = entry.is_meta();
        let added_arc = entry.arc_overhead();
        let replaced = self.lru.insert(key, entry, charged);
        if let Some((ref old, old_c)) = replaced {
            self.arc_overhead_bytes -= old.arc_overhead();
            if old.is_meta() {
                self.meta_bytes -= old_c;
                self.meta_entries -= 1;
            }
        }
        self.arc_overhead_bytes += added_arc;
        if is_meta {
            self.meta_bytes += charged;
            self.meta_entries += 1;
        }
        replaced.map(|(old, _)| old)
    }

    fn remove(&mut self, key: &Key) -> Option<Entry> {
        let (entry, charged) = self.lru.remove(key)?;
        self.lru.compact_if_sparse();
        self.arc_overhead_bytes -= entry.arc_overhead();
        if entry.is_meta() {
            self.meta_bytes -= charged;
            self.meta_entries -= 1;
        }
        Some(entry)
    }

    /// Removes every entry belonging to `file` from this shard and returns them for dropping
    /// outside the shard lock.
    fn remove_file(&mut self, file: FileId) -> Vec<Entry> {
        let removed = self.lru.remove_where(|k| k.0 == file);
        self.lru.compact_if_sparse();
        let mut out = Vec::with_capacity(removed.len());
        for (entry, charged) in removed {
            self.arc_overhead_bytes -= entry.arc_overhead();
            if entry.is_meta() {
                self.meta_bytes -= charged;
                self.meta_entries -= 1;
            }
            out.push(entry);
        }
        out
    }

    fn pop_lru(&mut self) -> Option<Entry> {
        let (entry, charged) = self.lru.pop_lru()?;
        self.arc_overhead_bytes -= entry.arc_overhead();
        if entry.is_meta() {
            self.meta_bytes -= charged;
            self.meta_entries -= 1;
        }
        Some(entry)
    }

    /// Evicts least recently used entries until total shard memory (`payload + LruIndex
    /// containers + Arc headers`) is at most `capacity` (or all entries when `capacity == 0`,
    /// including zero-charge entries). Compacts sparse `LruIndex` backing arenas before and
    /// periodically during eviction so shrinking a large shard reclaims dead arena memory while
    /// preserving the hot working set (`ADR-0113`, `ADR-0122`).
    fn evict_to_memory(&mut self, capacity: u64) -> Vec<Entry> {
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
        while !self.is_empty() && (capacity == 0 || self.memory_bytes() > capacity) {
            let Some(entry) = self.pop_lru() else {
                break;
            };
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
}

/// What a cache did (exit criterion 9: hit rate).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Lookups that found the block.
    pub hits: u64,
    /// Lookups that did not.
    pub misses: u64,
    /// Entries evicted for capacity (not by `evict_file` / `evict_all_of_file`).
    pub evictions: u64,
    /// Blocks inserted.
    pub inserts: u64,
    /// Charged bytes held (data blocks, chunks, custom segments, and run metadata combined).
    pub bytes: u64,
    /// Data blocks, chunks, and custom segment blocks held (excluding run metadata).
    pub blocks: u64,
    /// Run metadata lookups (index, Bloom filter, group directory) that hit in cache.
    pub meta_hits: u64,
    /// Run metadata lookups that missed in cache.
    pub meta_misses: u64,
    /// Run metadata entries inserted into cache.
    pub meta_inserts: u64,
    /// Run metadata entries currently held in cache.
    pub meta_entries: u64,
    /// Charged bytes of run metadata currently held in cache.
    pub meta_bytes: u64,
    /// Point lookups of the runs reading through this cache whose key was inside a run's key
    /// range, so its Bloom filter was probed (exit criterion 9).
    pub filter_probes: u64,
    /// Probes the filter answered "absent" (the run was skipped).
    pub filter_negatives: u64,
    /// Probes the filter passed but the run had no entry of the key at or below the read
    /// timestamp: the false positives, counted from above (a key whose only versions are newer
    /// than the read also counts).
    pub filter_false_positives: u64,
    /// Put values of entries-format blocks decoded (lazily, on first access; a projected decode
    /// counts too) by the runs reading through this cache.
    pub entry_values_decoded: u64,
    /// Values of column-format blocks decoded by the runs reading through this cache on the point
    /// path (point reads, `multi_get`, fetches; not scan cursors, compactions or columnar scans):
    /// one per value a point read hands out (found ids × needed slots).
    pub column_values_decoded: u64,
    /// Format-2 chunks read on the point path (point reads, `multi_get`, fetches), from the cache
    /// or the file; scans count theirs in `ScanStats::chunks_read`.
    pub chunks_read: u64,
}

/// A sharded LRU cache of decoded data blocks, column chunks, segment blocks, and run metadata
/// with byte charges, paired with a physical-slab [`SizeClassSlabCache`] (`ADR-0122`).
pub struct BlockCache {
    shards: Box<[Mutex<Shard>]>,
    slab_cache: Arc<SizeClassSlabCache>,
    configured_shard_capacity: u64,
    effective_shard_capacity: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    evictions: AtomicU64,
    inserts: AtomicU64,
    meta_hits: AtomicU64,
    meta_misses: AtomicU64,
    meta_inserts: AtomicU64,
    filter_probes: AtomicU64,
    filter_negatives: AtomicU64,
    filter_false_positives: AtomicU64,
    /// Lazy value decodes of the blocks read through this cache (shared with the blocks).
    entry_values_decoded: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// [`CacheStats::column_values_decoded`].
    column_values_decoded: AtomicU64,
    /// [`CacheStats::chunks_read`].
    chunks_read: AtomicU64,
    /// Returns true where a lookup is forbidden (the engine's commit section; debug builds
    /// assert it is false at every `get` and `insert`).
    forbidden: Option<fn() -> bool>,
    /// Whether a columnar scan may leave its chunks here ([`BlockCache::scan_chunk_room`]).
    scan_chunks: bool,
    /// O(1) live charged bytes across all shards.
    used_bytes: AtomicU64,
    /// Unified memory manager slot (`MemoryClass::Cache`).
    memory_slot: rizzdb_core::MemorySlot,
}

impl std::fmt::Debug for BlockCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockCache")
            .field("shard_capacity", &self.shard_capacity())
            .field("configured_shard_capacity", &self.configured_shard_capacity)
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl BlockCache {
    /// A cache of `capacity` charged bytes, split evenly across [`SHARDS`] shards, reporting live
    /// charged bytes to `memory_slot` (`MemoryClass::Cache`). A block whose charge exceeds a
    /// shard's capacity is not cached (the reader keeps its own copy).
    pub fn new(capacity: u64, memory_slot: rizzdb_core::MemorySlot) -> Self {
        Self::with_shards(capacity, SHARDS, memory_slot)
    }

    /// A cache of `capacity` charged bytes backed by the engine's shared
    /// [`rizzdb_core::MemoryArbitrator`] (`ADR-0121`, `ADR-0122`).
    pub fn with_arbitrator(
        capacity: u64,
        arbitrator: Arc<rizzdb_core::MemoryArbitrator>,
        memory_slot: rizzdb_core::MemorySlot,
    ) -> Self {
        Self::with_shards_and_arbitrator(capacity, SHARDS, arbitrator, memory_slot)
    }

    /// A cache with `shards` shards (tests use one, for a deterministic LRU order).
    ///
    /// # Panics
    ///
    /// Panics if `shards` is 0.
    pub fn with_shards(capacity: u64, shards: usize, memory_slot: rizzdb_core::MemorySlot) -> Self {
        let arbitrator = Arc::clone(memory_slot.manager().arbitrator());
        Self::with_shards_and_arbitrator(capacity, shards, arbitrator, memory_slot)
    }

    /// A cache with explicit `shards` count backed by `arbitrator` (`ADR-0122`).
    ///
    /// # Panics
    ///
    /// Panics if `shards` is 0.
    pub fn with_shards_and_arbitrator(
        capacity: u64,
        shards: usize,
        arbitrator: Arc<rizzdb_core::MemoryArbitrator>,
        memory_slot: rizzdb_core::MemorySlot,
    ) -> Self {
        assert!(shards > 0, "a cache has a shard");
        let shard_capacity = capacity / shards as u64;
        let base_slab_shards = if shards.is_power_of_two() {
            shards
        } else {
            SHARDS
        };
        let max_by_cap = if capacity == u64::MAX {
            base_slab_shards
        } else {
            let fit = usize::try_from(capacity / (arbitrator.slab_bytes() as u64))
                .unwrap_or(base_slab_shards);
            if fit <= 1 { 1 } else { 1usize << fit.ilog2() }
        };
        let slab_shards = base_slab_shards.min(max_by_cap).max(1);
        let slab_cache = Arc::new(SizeClassSlabCache::with_shards(arbitrator, slab_shards));
        slab_cache.set_effective_capacity(capacity);
        Self {
            // lock: leaf (sharded BlockCache)
            shards: (0..shards).map(|_| Mutex::new(Shard::default())).collect(),
            slab_cache,
            configured_shard_capacity: shard_capacity,
            effective_shard_capacity: AtomicU64::new(shard_capacity),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            inserts: AtomicU64::new(0),
            meta_hits: AtomicU64::new(0),
            meta_misses: AtomicU64::new(0),
            meta_inserts: AtomicU64::new(0),
            filter_probes: AtomicU64::new(0),
            filter_negatives: AtomicU64::new(0),
            filter_false_positives: AtomicU64::new(0),
            entry_values_decoded: std::sync::Arc::default(),
            column_values_decoded: AtomicU64::new(0),
            chunks_read: AtomicU64::new(0),
            forbidden: None,
            scan_chunks: true,
            used_bytes: AtomicU64::new(0),
            memory_slot,
        }
    }

    /// Embedded physical-slab [`SizeClassSlabCache`] backed by [`rizzdb_core::MemoryArbitrator`]
    /// (`ADR-0122`).
    #[inline]
    #[must_use]
    pub fn slab_cache(&self) -> &Arc<SizeClassSlabCache> {
        &self.slab_cache
    }

    /// Owning [`rizzdb_core::MemoryManager`] for this cache.
    #[inline]
    #[must_use]
    pub fn memory(&self) -> &Arc<rizzdb_core::MemoryManager> {
        self.memory_slot.manager()
    }

    /// Inserts a raw encoded payload into the physical-slab [`SizeClassSlabCache`] under
    /// `(file, offset, part)`.
    pub fn insert_raw(
        &self,
        file: FileId,
        offset: u64,
        part: u32,
        tag: SlabEntryTag,
        payload: &[u8],
    ) -> std::result::Result<(), SlabInsertSkip> {
        self.check_allowed();
        self.sync_slab_capacity();
        self.slab_cache
            .insert(SlabCacheKey::for_file(file, offset, part), tag, payload)
    }

    /// Returns an owned zero-copy [`SlabPin`] for a raw payload cached under `(file, offset, part)`
    /// readable outside shard locks (`ADR-0122`).
    pub fn get_raw(&self, file: FileId, offset: u64, part: u32) -> Option<SlabPin> {
        self.check_allowed();
        self.slab_cache
            .get_pinned(SlabCacheKey::for_file(file, offset, part))
    }

    /// Scan-resistant lookup returning an owned zero-copy [`SlabPin`] without LRU promotion.
    pub fn peek_raw(&self, file: FileId, offset: u64, part: u32) -> Option<SlabPin> {
        self.check_allowed();
        self.slab_cache
            .peek_pinned(SlabCacheKey::for_file(file, offset, part))
    }

    /// O(1) live charged payload bytes currently held across all shards.
    #[must_use]
    pub fn used_bytes(&self) -> u64 {
        self.used_bytes.load(Ordering::Relaxed)
    }

    /// Live `LruIndex` container + per-entry `Arc` overhead bytes currently held across all shards
    /// (counted alongside [`Self::used_bytes`] in `MemoryClass::Cache`).
    #[must_use]
    pub fn overhead_bytes(&self) -> u64 {
        self.shards
            .iter()
            .map(|s| lock(s).overhead_bytes())
            .fold(0u64, u64::saturating_add)
    }

    #[inline]
    fn adjust_used_bytes(&self, before: (u64, u64), after: (u64, u64)) {
        let (before_payload, before_mem) = before;
        let (after_payload, after_mem) = after;
        if after_payload > before_payload {
            self.used_bytes
                .fetch_add(after_payload - before_payload, Ordering::Relaxed);
        } else if before_payload > after_payload {
            self.used_bytes
                .fetch_sub(before_payload - after_payload, Ordering::Relaxed);
        }
        if after_mem > before_mem {
            self.memory_slot.add(after_mem - before_mem);
        } else if before_mem > after_mem {
            self.memory_slot.sub(before_mem - after_mem);
        }
    }

    /// Sets the check run (debug builds) at every lookup and insert: `forbidden()` must be
    /// false (the engine passes "inside the commit section", which never reads).
    #[must_use]
    pub fn with_guard(mut self, forbidden: fn() -> bool) -> Self {
        self.forbidden = Some(forbidden);
        self
    }

    /// **Test support:** no columnar scan leaves its chunks in this cache, so a test of the
    /// scan's own read and checks runs them on a table of any size.
    #[doc(hidden)]
    #[must_use]
    pub fn without_scan_chunks(mut self) -> Self {
        self.scan_chunks = false;
        self
    }

    /// The bytes of chunks one columnar scan may leave in the cache: one part in
    /// [`crate::run::SCAN_CACHE_SHARE`] of the capacity.
    pub fn scan_chunk_room(&self) -> u64 {
        if self.scan_chunks {
            self.capacity() / crate::run::SCAN_CACHE_SHARE
        } else {
            0
        }
    }

    fn check_allowed(&self) {
        debug_assert!(
            !self.forbidden.is_some_and(|f| f()),
            "engine bug: a block-cache access where reads are forbidden (the commit section)"
        );
    }

    fn shard(&self, key: &Key) -> MutexGuard<'_, Shard> {
        // Allocation-free hash of the key. The part is in it: a group's chunks spread over
        // the shards, so groups that are large against a shard still fill the cache evenly
        // (docs/internals/storage-and-wal.md, amendment of 2026-12-05).
        let mut h = key.0.get().wrapping_mul(0x9e37_79b9_7f4a_7c15);
        h ^= key.1.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h ^= u64::from(key.2).wrapping_mul(0xd6e8_feb8_6659_fd93);
        h ^= h >> 30;
        h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
        h ^= h >> 31;
        // Below SHARDS.
        #[allow(clippy::cast_possible_truncation)]
        let i = (h % self.shards.len() as u64) as usize;
        lock(&self.shards[i])
    }

    /// The block at `offset` of `file`, if cached (it becomes the most recently used).
    /// A hit reconciles the block's grown charge and evicts back to the capacity.
    pub fn get(&self, file: FileId, offset: u64) -> Option<Arc<Block>> {
        match self.get_entry((file, offset, 0), false) {
            Some(Entry::Block(b)) => Some(b),
            _ => None,
        }
    }

    /// Chunk `part − 1` of the group at `offset` of `file`, if cached (it becomes the most
    /// recently used; a hit or a miss is counted).
    pub fn get_chunk(&self, file: FileId, offset: u64, part: u32) -> Option<Arc<CheckedChunk>> {
        match self.get_entry((file, offset, part), false) {
            Some(Entry::Chunk(c)) => Some(c),
            _ => None,
        }
    }

    /// Custom typed entry cached under `(file, offset, part)` (e.g. a decoded derived-index
    /// segment block, ADR-0083). Promotes to MRU and counts hits/misses like `get`.
    pub fn get_custom<T: Send + Sync + 'static>(
        &self,
        file: FileId,
        offset: u64,
        part: u32,
    ) -> Option<Arc<T>> {
        self.get_custom_any(file, offset, part)
            .and_then(|v| v.downcast::<T>().ok())
    }

    /// Type-erased custom entry lookup for object-safe cache traits (ADR-0083).
    pub fn get_custom_any(
        &self,
        file: FileId,
        offset: u64,
        part: u32,
    ) -> Option<Arc<dyn std::any::Any + Send + Sync>> {
        match self.get_entry((file, offset, part), false) {
            Some(Entry::Custom { value, .. }) => Some(value),
            _ => None,
        }
    }

    /// Run metadata entry (index, Bloom filter, group directory) cached under
    /// `(file, offset, part)` (ADR-0014). Promotes to MRU, competes in the same sharded LRU
    /// and `MemoryClass::Cache` slot as data blocks, and records hits/misses in
    /// [`CacheStats::meta_hits`] / [`CacheStats::meta_misses`].
    pub fn get_meta<T: Send + Sync + 'static>(
        &self,
        file: FileId,
        offset: u64,
        part: u32,
    ) -> Option<Arc<T>> {
        match self.get_entry((file, offset, part), true) {
            Some(Entry::Meta { value, .. }) => value.downcast::<T>().ok(),
            _ => None,
        }
    }

    /// Peeks a cached run metadata entry without promoting it in the LRU or counting hits/misses
    /// (used by isolated cursors and uncached batch reads).
    pub fn peek_meta<T: Send + Sync + 'static>(
        &self,
        file: FileId,
        offset: u64,
        part: u32,
    ) -> Option<Arc<T>> {
        match self.peek_entry((file, offset, part)) {
            Some(Entry::Meta { value, .. }) => value.downcast::<T>().ok(),
            _ => None,
        }
    }

    fn get_entry(&self, key: Key, is_meta: bool) -> Option<Entry> {
        self.check_allowed();
        let (found, evicted) = {
            let mut s = self.shard(&key);
            let before = (s.bytes(), s.memory_bytes());
            let shard_cap = self.shard_capacity();
            let found = s.touch(key);
            let evicted = if (shard_cap == 0 && !s.is_empty()) || s.memory_bytes() > shard_cap {
                s.evict_to_memory(shard_cap)
            } else {
                Vec::new()
            };
            self.adjust_used_bytes(before, (s.bytes(), s.memory_bytes()));
            (found, evicted)
        };
        if is_meta {
            if found.is_some() {
                self.meta_hits.fetch_add(1, Ordering::Relaxed);
            } else {
                self.meta_misses.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            let (counter, profiled) = if found.is_some() {
                (&self.hits, rizzdb_core::profile::Counter::BlockCacheHits)
            } else {
                (
                    &self.misses,
                    rizzdb_core::profile::Counter::BlockCacheMisses,
                )
            };
            counter.fetch_add(1, Ordering::Relaxed);
            rizzdb_core::profile::count(profiled, 1);
        }
        if !evicted.is_empty() {
            self.evictions
                .fetch_add(evicted.len() as u64, Ordering::Relaxed);
            drop(evicted);
        }
        found
    }

    /// The cached block of `(file, offset)` without promoting it in the LRU order or counting a
    /// hit or a miss (columnar scans are scan-resistant).
    pub fn peek(&self, file: FileId, offset: u64) -> Option<Arc<Block>> {
        match self.peek_entry((file, offset, 0)) {
            Some(Entry::Block(b)) => Some(b),
            _ => None,
        }
    }

    /// [`BlockCache::peek`] for a chunk (scans and run cursors: no promotion, no hit or miss
    /// counted).
    pub fn peek_chunk(&self, file: FileId, offset: u64, part: u32) -> Option<Arc<CheckedChunk>> {
        match self.peek_entry((file, offset, part)) {
            Some(Entry::Chunk(c)) => Some(c),
            _ => None,
        }
    }

    fn peek_entry(&self, key: Key) -> Option<Entry> {
        self.check_allowed();
        self.shard(&key).peek(&key)
    }

    /// Caches `block` (replacing a cached copy), then evicts least recently used blocks of its
    /// shard until the shard is within its capacity. Evicted blocks are dropped by the shard
    /// only after the lock is released.
    pub fn insert(&self, file: FileId, offset: u64, block: Arc<Block>) {
        self.insert_entry((file, offset, 0), Entry::Block(block));
    }

    /// Caches a checked chunk as part `part` of the group at `offset`, as [`BlockCache::insert`]
    /// does a block.
    pub fn insert_chunk(&self, file: FileId, offset: u64, part: u32, chunk: Arc<CheckedChunk>) {
        self.insert_entry((file, offset, part), Entry::Chunk(chunk));
    }

    /// Caches a custom typed entry under `(file, offset, part)` with fixed byte charge `charge`
    /// (counted in the cache's `MemoryManager` slot and evicted by LRU, ADR-0083).
    pub fn insert_custom<T: Send + Sync + 'static>(
        &self,
        file: FileId,
        offset: u64,
        part: u32,
        value: Arc<T>,
        charge: u64,
    ) {
        self.insert_custom_any(file, offset, part, value, charge);
    }

    /// Type-erased custom entry insert for object-safe cache traits (ADR-0083).
    pub fn insert_custom_any(
        &self,
        file: FileId,
        offset: u64,
        part: u32,
        value: Arc<dyn std::any::Any + Send + Sync>,
        charge: u64,
    ) {
        self.insert_entry((file, offset, part), Entry::Custom { value, charge });
    }

    /// Caches a run metadata entry (index, Bloom filter, or group directory) under
    /// `(file, offset, part)` with fixed byte charge `charge` (ADR-0014). Shares the sharded
    /// LRU and `MemoryClass::Cache` slot with data blocks and records inserts in
    /// [`CacheStats::meta_inserts`].
    pub fn insert_meta<T: Send + Sync + 'static>(
        &self,
        file: FileId,
        offset: u64,
        part: u32,
        value: Arc<T>,
        charge: u64,
    ) {
        self.insert_entry((file, offset, part), Entry::Meta { value, charge });
    }

    fn insert_entry(&self, key: Key, entry: Entry) {
        let _pause = rizzdb_core::QueryAllocScope::pause();
        self.check_allowed();
        let is_meta = entry.is_meta();
        let c = entry.charge();
        let entry_direct = c.saturating_add(entry.arc_overhead());
        let min_entry_mem =
            entry_direct.saturating_add(LruIndex::<Key, Entry>::min_non_empty_container_bytes());
        let mut evicted = Vec::new();
        let replaced;
        {
            let mut s = self.shard(&key);
            let before = (s.bytes(), s.memory_bytes());
            let shard_cap = self.shard_capacity();
            if shard_cap == 0 || min_entry_mem > shard_cap {
                return;
            }
            // Reconcile the most recently cached block's charge in O(1): sequential scans decode
            // lazy rows after `insert` without re-touching the block via `get`.
            s.reconcile_tail();
            // Pre-evict LRU entries before inserting so `LruIndex` reuses freed `nodes`/`map`
            // slots instead of doubling backing containers past `shard_cap` and flushing the
            // shard.
            while !s.is_empty() {
                let existing = s.existing_entry_cost(&key);
                let growth = s.lru.projected_insert_growth(existing.is_some());
                let projected = s
                    .memory_bytes()
                    .saturating_sub(existing.unwrap_or(0))
                    .saturating_add(entry_direct)
                    .saturating_add(growth);
                if projected <= shard_cap {
                    break;
                }
                let Some(ev) = s.pop_lru() else {
                    break;
                };
                evicted.push(ev);
            }
            replaced = s.insert(key, entry, c);
            evicted.extend(s.evict_to_memory(shard_cap));
            self.adjust_used_bytes(before, (s.bytes(), s.memory_bytes()));
        }
        if is_meta {
            self.meta_inserts.fetch_add(1, Ordering::Relaxed);
        } else {
            self.inserts.fetch_add(1, Ordering::Relaxed);
        }
        if !evicted.is_empty() {
            self.evictions
                .fetch_add(evicted.len() as u64, Ordering::Relaxed);
        }
        drop((evicted, replaced));
        self.sync_slab_capacity();
        self.evict_lru_for_pinned_slabs();
        self.memory_slot.manager().reclaim_if_pressured();
    }

    #[inline]
    fn effective_total_cap(&self) -> Option<u64> {
        if self.configured_shard_capacity >= u64::MAX / (self.shards.len() as u64) {
            None
        } else {
            Some(self.capacity())
        }
    }

    /// Re-synchronizes `SizeClassSlabCache::effective_capacity` to `cap - lru_bytes`, re-checking
    /// `self.capacity()` post-store so a preempted thread can never overwrite a concurrent
    /// `set_effective_capacity` shrink with a stale larger ceiling.
    fn sync_slab_capacity(&self) {
        for _ in 0..2 {
            let Some(cap) = self.effective_total_cap() else {
                return;
            };
            let rem = cap.saturating_sub(self.memory_slot.get());
            if self.slab_cache.effective_capacity() == rem {
                return;
            }
            self.slab_cache.set_effective_capacity(rem);
        }
    }

    /// When active `SlabPin`s prevent `SizeClassSlabCache` from shrinking to `cap - lru_bytes`,
    /// evicts `LruIndex` shards down to `(cap - pinned_slab) / n_shards` so combined
    /// `LruIndex + SizeClassSlabCache` usage stays bounded by `cap`.
    fn evict_lru_for_pinned_slabs(&self) {
        let Some(cap) = self.effective_total_cap() else {
            return;
        };
        let slab_bytes = self.slab_cache.resident_bytes_approx();
        if slab_bytes == 0 || self.memory_slot.get().saturating_add(slab_bytes) <= cap {
            return;
        }
        let lru_shard_cap =
            (cap.saturating_sub(slab_bytes) / self.shards.len() as u64).min(self.shard_capacity());
        for shard in &self.shards {
            let evicted = {
                let mut s = lock(shard);
                let before = (s.bytes(), s.memory_bytes());
                let evicted =
                    if (lru_shard_cap == 0 && !s.is_empty()) || s.memory_bytes() > lru_shard_cap {
                        s.evict_to_memory(lru_shard_cap)
                    } else {
                        Vec::new()
                    };
                self.adjust_used_bytes(before, (s.bytes(), s.memory_bytes()));
                evicted
            };
            if !evicted.is_empty() {
                self.evictions
                    .fetch_add(evicted.len() as u64, Ordering::Relaxed);
                drop(evicted);
            }
        }
    }

    /// Evicts the entries of `file` at `keys`, `(offset, part)` pairs (a run handle's blocks or
    /// chunks, when it drops); one shard hold per entry.
    pub fn evict_file(&self, file: FileId, keys: impl IntoIterator<Item = (u64, u32)>) {
        let _pause = rizzdb_core::QueryAllocScope::pause();
        for (offset, part) in keys {
            let key = (file, offset, part);
            // Dropped after the shard lock is released.
            let removed = {
                let mut s = self.shard(&key);
                let before = (s.bytes(), s.memory_bytes());
                let removed = s.remove(&key);
                self.adjust_used_bytes(before, (s.bytes(), s.memory_bytes()));
                removed
            };
            drop(removed);
            let _ = self
                .slab_cache
                .remove(SlabCacheKey::for_file(file, offset, part));
        }
        self.sync_slab_capacity();
    }

    /// Evicts every cached entry (data blocks, chunks, custom segments, run metadata, and raw
    /// physical-slab payloads) belonging to `file` across all shards, in memory with zero disk I/O
    /// (ADR-0014, ADR-0122).
    pub fn evict_all_of_file(&self, file: FileId) {
        let _pause = rizzdb_core::QueryAllocScope::pause();
        for shard in &self.shards {
            let removed = {
                let mut s = lock(shard);
                let before = (s.bytes(), s.memory_bytes());
                let removed = s.remove_file(file);
                self.adjust_used_bytes(before, (s.bytes(), s.memory_bytes()));
                removed
            };
            drop(removed);
        }
        let _ = self.slab_cache.evict_file(file);
        self.sync_slab_capacity();
    }

    /// Dynamically adjusts the cache's effective byte capacity (clamped to
    /// [`Self::configured_capacity`]), immediately evicting least-recently-used blocks across all
    /// shards and shrinking the embedded [`SizeClassSlabCache`] to the remaining capacity when the
    /// effective capacity shrinks (`ADR-0014`, `ADR-0122`). Must be called outside the commit
    /// section.
    pub fn set_effective_capacity(&self, capacity: u64) {
        let _pause = rizzdb_core::QueryAllocScope::pause();
        let capped = capacity.min(self.configured_capacity());
        let target_shard = (capped / self.shards.len() as u64).min(self.configured_shard_capacity);
        let target_total = target_shard.saturating_mul(self.shards.len() as u64);
        let prev_cap = self.effective_shard_capacity.load(Ordering::Acquire);
        let cur_lru = self.memory_slot.get();
        let cur_slab = self.slab_cache.resident_bytes_approx();
        let expected_slab_cap =
            if self.configured_shard_capacity >= u64::MAX / (self.shards.len() as u64) {
                self.slab_cache.effective_capacity()
            } else {
                target_total.saturating_sub(cur_lru)
            };
        if prev_cap == target_shard
            && cur_lru <= target_total
            && cur_lru.saturating_add(cur_slab) <= target_total
            && self.slab_cache.effective_capacity() == expected_slab_cap
        {
            return;
        }
        self.check_allowed();
        let prev = self
            .effective_shard_capacity
            .swap(target_shard, Ordering::AcqRel);
        if target_shard < prev || target_shard == 0 || self.memory_slot.get() > target_total {
            for shard in &self.shards {
                let evicted = {
                    let mut s = lock(shard);
                    let before = (s.bytes(), s.memory_bytes());
                    let cap = self.shard_capacity();
                    let evicted = if (cap == 0 && !s.is_empty()) || s.memory_bytes() > cap {
                        s.evict_to_memory(cap)
                    } else {
                        Vec::new()
                    };
                    self.adjust_used_bytes(before, (s.bytes(), s.memory_bytes()));
                    evicted
                };
                if !evicted.is_empty() {
                    self.evictions
                        .fetch_add(evicted.len() as u64, Ordering::Relaxed);
                    drop(evicted);
                }
            }
        }
        self.sync_slab_capacity();
        self.evict_lru_for_pinned_slabs();
    }

    /// Counters and current contents.
    pub fn stats(&self) -> CacheStats {
        let (mut bytes, mut blocks, mut meta_bytes, mut meta_entries) = (0, 0, 0, 0);
        for s in &self.shards {
            let s = lock(s);
            bytes += s.bytes();
            meta_bytes += s.meta_bytes;
            meta_entries += s.meta_entries;
            blocks += (s.len() as u64).saturating_sub(s.meta_entries);
        }
        CacheStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            inserts: self.inserts.load(Ordering::Relaxed),
            bytes,
            blocks,
            meta_hits: self.meta_hits.load(Ordering::Relaxed),
            meta_misses: self.meta_misses.load(Ordering::Relaxed),
            meta_inserts: self.meta_inserts.load(Ordering::Relaxed),
            meta_entries,
            meta_bytes,
            filter_probes: self.filter_probes.load(Ordering::Relaxed),
            filter_negatives: self.filter_negatives.load(Ordering::Relaxed),
            filter_false_positives: self.filter_false_positives.load(Ordering::Relaxed),
            entry_values_decoded: self
                .entry_values_decoded
                .load(std::sync::atomic::Ordering::Relaxed),
            column_values_decoded: self.column_values_decoded.load(Ordering::Relaxed),
            chunks_read: self.chunks_read.load(Ordering::Relaxed),
        }
    }

    /// Counts a format-2 chunk read by a run reading through this cache, from the cache or
    /// the file ([`CacheStats::chunks_read`]; measurement).
    pub(crate) fn count_chunk_read(&self) {
        self.chunks_read.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts `n` values of a column-format block decoded by a run reading through this cache
    /// ([`CacheStats::column_values_decoded`]; measurement).
    pub(crate) fn count_column_values(&self, n: u64) {
        self.column_values_decoded.fetch_add(n, Ordering::Relaxed);
    }

    /// The counter the blocks a run reads through this cache count their lazy value decodes
    /// in ([`CacheStats::entry_values_decoded`]).
    pub fn entry_values_counter(&self) -> std::sync::Arc<std::sync::atomic::AtomicU64> {
        self.entry_values_decoded.clone()
    }

    /// Counts a Bloom filter probe of a run reading through this cache (measurement).
    pub(crate) fn count_filter_probe(&self, passed: bool) {
        self.filter_probes.fetch_add(1, Ordering::Relaxed);
        if !passed {
            self.filter_negatives.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Counts a probe that passed the filter but found no entry (measurement).
    pub(crate) fn count_filter_false_positive(&self) {
        self.filter_false_positives.fetch_add(1, Ordering::Relaxed);
    }

    /// The effective capacity of one shard in charged bytes.
    pub fn shard_capacity(&self) -> u64 {
        self.effective_shard_capacity.load(Ordering::Acquire)
    }

    /// The effective capacity of all shards in charged bytes.
    pub fn capacity(&self) -> u64 {
        self.shard_capacity() * self.shards.len() as u64
    }

    /// The configured maximum capacity of all shards in charged bytes.
    pub fn configured_capacity(&self) -> u64 {
        self.configured_shard_capacity * self.shards.len() as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::Tree;

    /// A decoded key-tree block of `n` tombstones (keys `k0000`, ...).
    pub(crate) fn block(n: u32) -> Arc<Block> {
        let mut b = Vec::new();
        for i in 0..n {
            let mut key = format!("k{i:04}").into_bytes();
            key.extend_from_slice(&u64::from(i).to_be_bytes());
            b.extend_from_slice(&(key.len() as u32).to_le_bytes());
            b.extend_from_slice(&key);
            b.extend_from_slice(&1u64.to_le_bytes());
            b.push(0);
        }
        b.extend_from_slice(&n.to_le_bytes());
        let crc = rizzdb_log::crc32c(&b);
        b.extend_from_slice(&crc.to_le_bytes());
        Arc::new(Block::decode(&b, Tree::Index(rizzdb_core::IndexId::ZERO)).unwrap())
    }

    /// A lazy row-tree block of `n` rows `(i, "text i")` (keys = sequences `0..n`).
    fn row_block(n: u64) -> Arc<Block> {
        let mut b = Vec::new();
        for i in 0..n {
            let key = crate::key::row_key(i);
            b.extend_from_slice(&8u32.to_le_bytes());
            b.extend_from_slice(&key);
            b.extend_from_slice(&1u64.to_le_bytes());
            b.push(1);
            let row = rizzdb_core::Row::new(vec![
                rizzdb_core::Value::Int64(i64::try_from(i).unwrap()),
                rizzdb_core::Value::text(&format!("text {i}")),
            ]);
            let v = crate::run::encode_row_value(&row);
            b.extend_from_slice(&u32::try_from(v.len()).unwrap().to_le_bytes());
            b.extend_from_slice(&v);
        }
        b.extend_from_slice(&u32::try_from(n).unwrap().to_le_bytes());
        let crc = rizzdb_log::crc32c(&b);
        b.extend_from_slice(&crc.to_le_bytes());
        Arc::new(Block::decode(&b, Tree::Rows).unwrap())
    }

    fn test_slot() -> rizzdb_core::MemorySlot {
        rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache)
    }

    /// Exact `LruIndex` container bytes for a 1-shard cache holding `n` entries, plus one initial
    /// 4-slot `free` allocation reserved for steady-state eviction reuse.
    pub(crate) fn test_shard_overhead(n: usize) -> u64 {
        let mut lru = LruIndex::<Key, Entry>::new();
        for i in 0..n as u64 {
            lru.insert((FileId(0), i, 0), Entry::Block(block(1)), 1);
        }
        lru.container_heap_bytes() + (4 * std::mem::size_of::<usize>()) as u64
    }

    /// A lazy block's charge grows with each first decode (not with a repeated or a projected
    /// one), and the cache charges the growth at the next `get`.
    #[test]
    fn growth_is_charged_at_the_next_get() {
        let b = row_block(8);
        let base = charge(&b);
        let cache = BlockCache::with_shards(1 << 20, 1, test_slot());
        cache.insert(FileId(1), 0, b.clone());
        assert_eq!(cache.stats().bytes, base);
        b.value_columns(3, &[0]).unwrap();
        assert_eq!(charge(&b), base, "a projected decode keeps nothing");
        b.value(3).unwrap();
        let one = charge(&b) - base;
        assert!(one > 0);
        b.value(3).unwrap();
        assert_eq!(charge(&b), base + one, "a second access adds nothing");
        assert_eq!(cache.stats().bytes, base, "not reconciled yet");
        assert!(cache.get(FileId(1), 0).is_some());
        assert_eq!(cache.stats().bytes, base + one);
        for i in 0..8 {
            b.value(i).unwrap();
        }
        assert!(cache.get(FileId(1), 0).is_some());
        assert_eq!(cache.stats().bytes, charge(&b));
    }

    /// Eviction and removal subtract the charge the shard recorded, grown or not, so the
    /// shard's bytes stay the sum of its blocks' recorded charges.
    #[test]
    fn eviction_accounts_for_grown_blocks() {
        let cache = BlockCache::with_shards(1 << 20, 1, test_slot());
        let (a, b) = (row_block(8), row_block(8));
        cache.insert(FileId(1), 0, a.clone());
        cache.insert(FileId(1), 1, b.clone());
        a.value(0).unwrap();
        assert!(cache.get(FileId(1), 0).is_some()); // `a` reconciled
        b.value(0).unwrap(); // `b` grown, not reconciled
        let base = charge(&row_block(8));
        assert_eq!(
            cache.stats().bytes,
            charge(&a) + base,
            "`b` counted at its base"
        );
        cache.evict_file(FileId(1), [(0, 0), (1, 0)]);
        let s = cache.stats();
        assert_eq!((s.blocks, s.bytes), (0, 0));
    }

    /// A block grown past what its shard has left evicts the least recently used others at
    /// its next `get`; one grown past the whole capacity is evicted itself (its reader keeps
    /// it). After every `get` the shard is within its capacity.
    #[test]
    fn a_block_grown_over_capacity_evicts_others() {
        let base = charge(&row_block(8));
        let ov3 = test_shard_overhead(3);
        let cache = BlockCache::with_shards(3 * base + base / 2 + ov3, 1, test_slot());
        let blocks: Vec<_> = (0..3).map(|_| row_block(8)).collect();
        for (off, b) in blocks.iter().enumerate() {
            cache.insert(FileId(1), off as u64, b.clone());
        }
        assert_eq!(cache.stats().blocks, 3);
        for i in 0..8 {
            blocks[2].value(i).unwrap();
        }
        assert!(
            charge(&blocks[2]) > base + base / 2,
            "it grew past the free space"
        );
        assert!(cache.get(FileId(1), 2).is_some());
        let s = cache.stats();
        assert!(
            s.bytes + cache.overhead_bytes() <= cache.shard_capacity(),
            "{s:?}"
        );
        assert!(
            cache.get(FileId(1), 0).is_none(),
            "the least recently used went first"
        );
        assert!(cache.get(FileId(1), 2).is_some());
        assert!(s.evictions >= 1);
        // Grown past the whole capacity: a get returns it and evicts it.
        let ov1 = test_shard_overhead(1);
        let small = BlockCache::with_shards(base + base / 4 + ov1, 1, test_slot());
        let big = row_block(8);
        small.insert(FileId(2), 0, big.clone());
        for i in 0..8 {
            big.value(i).unwrap();
        }
        assert!(small.get(FileId(2), 0).is_some(), "the reader gets it");
        let s = small.stats();
        assert_eq!((s.blocks, s.bytes), (0, 0));
        assert_eq!(small.overhead_bytes(), 0);
        assert!(small.get(FileId(2), 0).is_none());
    }

    /// LRU order within a shard, byte charges, capacity evictions, hits and misses.
    #[test]
    fn lru_order_and_charges() {
        let b = block(4);
        let c = charge(&b);
        // Four 13-byte tombstone entries (4 + 13 + 8 + 1 bytes each) plus the 8-byte trailer kept
        // zero-copy in `raw`, their `u32` offsets, and the `Arc<Block>`.
        let slots = 4 * ((4 + 13 + 8 + 1) + std::mem::size_of::<u32>()) + 8;
        assert_eq!(c, (16 + std::mem::size_of::<Block>() + slots) as u64);
        let ov = test_shard_overhead(3);
        let cap = 3 * c + ov;
        let cache = BlockCache::with_shards(cap, 1, test_slot());
        let f = FileId(1);
        for off in [10, 20, 30] {
            cache.insert(f, off, block(4));
        }
        assert_eq!(cache.stats().bytes, 3 * c);
        assert!(cache.get(f, 10).is_some(), "10 becomes the most recent");
        cache.insert(f, 40, block(4));
        assert!(cache.get(f, 20).is_none(), "20 was the least recently used");
        for off in [10, 30, 40] {
            assert!(cache.get(f, off).is_some(), "{off}");
        }
        // Re-inserting a cached block replaces it without growing the charge.
        cache.insert(f, 40, block(4));
        let s = cache.stats();
        assert_eq!((s.blocks, s.bytes, s.evictions), (3, 3 * c, 1));
        assert_eq!((s.hits, s.misses, s.inserts), (4, 1, 5));
        assert!(s.bytes + cache.overhead_bytes() <= cap);
        // A larger block evicts as many as needed.
        cache.insert(f, 50, block(9));
        let s = cache.stats();
        assert!(
            s.bytes <= 3 * c && s.bytes + cache.overhead_bytes() <= cap,
            "{s:?}"
        );
        assert!(cache.get(f, 50).is_some());
        // A block above the shard capacity is not cached.
        cache.insert(f, 60, block(40));
        assert!(cache.get(f, 60).is_none());
    }

    /// Eviction drops only the cache's reference: a reader keeps its block; `evict_file`
    /// removes exactly that file's blocks.
    #[test]
    fn readers_keep_evicted_blocks_and_files_evict_alone() {
        let cache = BlockCache::new(1 << 20, test_slot());
        for off in 0..50 {
            cache.insert(FileId(1), off, block(3));
            cache.insert(FileId(2), off, block(3));
        }
        let held = cache.get(FileId(1), 7).unwrap();
        cache.evict_file(FileId(1), (0..50).map(|o| (o, 0)));
        let s = cache.stats();
        assert_eq!(s.blocks, 50);
        assert_eq!(s.evictions, 0, "file evictions are not capacity evictions");
        assert!(cache.get(FileId(1), 7).is_none());
        assert!(cache.get(FileId(2), 7).is_some());
        assert_eq!((held.len(), &held.key(2)[..5]), (3, &b"k0002"[..]));
        // Capacity: 16 shards of 1 KiB; every shard stays within its share.
        let small = BlockCache::new(16 * 1024, test_slot());
        for off in 0..1_000 {
            small.insert(FileId(3), off, block(3));
        }
        let s = small.stats();
        assert!(
            s.bytes + small.overhead_bytes() <= 16 * 1024 && s.evictions > 0,
            "{s:?}"
        );
        assert!(s.blocks >= 16, "every shard holds blocks: {s:?}");
    }

    #[test]
    fn set_effective_capacity_evicts_immediately_and_clamps_to_configured() {
        let b = block(4);
        let c = charge(&b);
        let ov4 = test_shard_overhead(4);
        let cap4 = 4 * c + ov4;
        let cap2 = 2 * c + ov4;
        let cache = BlockCache::with_shards(cap4, 1, test_slot());
        let f = FileId(7);
        for off in [1, 2, 3, 4] {
            cache.insert(f, off, block(4));
        }
        assert_eq!((cache.stats().blocks, cache.stats().bytes), (4, 4 * c));

        // Shrinking effective capacity to 2 blocks evicts the 2 oldest blocks (1 and 2) immediately.
        cache.set_effective_capacity(cap2);
        assert_eq!(cache.capacity(), cap2);
        assert_eq!((cache.stats().blocks, cache.stats().bytes), (2, 2 * c));
        assert!(cache.used_bytes() + cache.overhead_bytes() <= cap2);
        assert!(cache.get(f, 1).is_none());
        assert!(cache.get(f, 2).is_none());
        assert!(cache.get(f, 3).is_some());
        assert!(cache.get(f, 4).is_some());

        // Shrinking to 0 evicts everything and refuses new inserts.
        cache.set_effective_capacity(0);
        assert_eq!((cache.stats().blocks, cache.stats().bytes), (0, 0));
        assert_eq!(cache.overhead_bytes(), 0);
        cache.insert(f, 5, block(4));
        assert_eq!(cache.stats().blocks, 0);

        // Raising past configured_capacity clamps back to configured_capacity.
        cache.set_effective_capacity(100 * c);
        assert_eq!(cache.capacity(), cap4);
        assert_eq!(cache.configured_capacity(), cap4);
        cache.insert(f, 5, block(4));
        assert_eq!(cache.stats().blocks, 1);
    }

    #[test]
    fn custom_entries_lru_charge_and_eviction() {
        let cap = 256 + 2 * ARC_CONTROL_BLOCK_BYTES + test_shard_overhead(2);
        let cache = BlockCache::with_shards(cap, 1, test_slot());
        let f = FileId(77);
        assert!(cache.get_custom::<Vec<u8>>(f, 0, 1).is_none());

        cache.insert_custom(f, 0, 1, Arc::new(vec![1u8; 64]), 100);
        cache.insert_custom(f, 100, 1, Arc::new(vec![2u8; 64]), 100);
        assert_eq!(cache.used_bytes(), 200);
        assert_eq!(cache.get_custom::<Vec<u8>>(f, 0, 1).unwrap().len(), 64);
        // Wrong type downcast returns None without corrupting the entry.
        assert!(cache.get_custom::<String>(f, 0, 1).is_none());
        // Inserting a 3rd 100-byte entry evicts LRU (offset 100, since offset 0 was touched).
        cache.insert_custom(f, 200, 1, Arc::new(vec![3u8; 64]), 100);
        assert_eq!(cache.used_bytes(), 200);
        assert!(cache.used_bytes() + cache.overhead_bytes() <= cap);
        assert!(cache.get_custom::<Vec<u8>>(f, 100, 1).is_none());
        assert!(cache.get_custom::<Vec<u8>>(f, 0, 1).is_some());
        assert!(cache.get_custom::<Vec<u8>>(f, 200, 1).is_some());

        cache.evict_file(f, [(0, 1), (200, 1)]);
        assert_eq!(cache.used_bytes(), 0);
        assert_eq!(cache.overhead_bytes(), 0);
        assert!(cache.get_custom::<Vec<u8>>(f, 0, 1).is_none());
    }

    #[test]
    fn meta_entries_share_lru_and_memory_slot_and_evict_all_of_file() {
        let mgr = rizzdb_core::MemoryManager::new(1 << 20);
        let slot = mgr.slot(rizzdb_core::MemoryClass::Cache);
        let b = block(4);
        let b_charge = charge(&b);
        let cap = 2 * b_charge + 2 * ARC_CONTROL_BLOCK_BYTES + test_shard_overhead(2);
        let cache = BlockCache::with_shards(cap, 1, slot);
        let f1 = FileId(10);
        let f2 = FileId(11);

        // Insert a data block and a run-metadata entry into the same shard.
        cache.insert(f1, 0, b.clone());
        cache.insert_meta(f1, 100, u32::MAX - 2, Arc::new(42usize), b_charge);
        let s = cache.stats();
        assert_eq!((s.blocks, s.meta_entries), (1, 1));
        assert_eq!(s.meta_bytes, b_charge);
        assert_eq!(s.bytes, 2 * b_charge);
        assert_eq!(cache.used_bytes(), 2 * b_charge);
        assert!(cache.overhead_bytes() > 0);
        assert_eq!(
            mgr.used(rizzdb_core::MemoryClass::Cache),
            cache.used_bytes() + cache.overhead_bytes()
        );
        assert!(mgr.used(rizzdb_core::MemoryClass::Cache) <= cap);
        assert_eq!(s.inserts, 1);
        assert_eq!(s.meta_inserts, 1);

        // `get_meta` promotes metadata to MRU and counts `meta_hits` (not `hits`).
        assert_eq!(*cache.get_meta::<usize>(f1, 100, u32::MAX - 2).unwrap(), 42);
        assert!(cache.get_meta::<usize>(f1, 200, u32::MAX - 2).is_none());
        let s = cache.stats();
        assert_eq!((s.meta_hits, s.meta_misses), (1, 1));
        assert_eq!((s.hits, s.misses), (0, 0));

        // `peek_meta` does not change hits/misses or LRU order.
        assert_eq!(
            *cache.peek_meta::<usize>(f1, 100, u32::MAX - 2).unwrap(),
            42
        );
        assert_eq!((cache.stats().meta_hits, cache.stats().meta_misses), (1, 1));

        // Inserting a second file's metadata evicts the LRU data block of `f1`.
        cache.insert_meta(f2, 100, u32::MAX - 1, Arc::new(99usize), b_charge);
        assert!(cache.peek(f1, 0).is_none(), "data block evicted by LRU");
        assert!(cache.peek_meta::<usize>(f1, 100, u32::MAX - 2).is_some());
        assert!(cache.peek_meta::<usize>(f2, 100, u32::MAX - 1).is_some());
        assert_eq!(cache.stats().evictions, 1);

        // `evict_all_of_file(f1)` drops only `f1`'s entries without touching `f2`.
        cache.evict_all_of_file(f1);
        assert!(cache.peek_meta::<usize>(f1, 100, u32::MAX - 2).is_none());
        assert!(cache.peek_meta::<usize>(f2, 100, u32::MAX - 1).is_some());
        let s = cache.stats();
        assert_eq!(
            (s.blocks, s.meta_entries, s.meta_bytes, s.bytes),
            (0, 1, b_charge, b_charge)
        );
        assert_eq!(
            mgr.used(rizzdb_core::MemoryClass::Cache),
            cache.used_bytes() + cache.overhead_bytes()
        );

        cache.evict_all_of_file(f2);
        assert_eq!(cache.used_bytes(), 0);
        assert_eq!(cache.overhead_bytes(), 0);
        assert_eq!(mgr.used(rizzdb_core::MemoryClass::Cache), 0);
        assert_eq!(cache.stats().meta_entries, 0);
    }

    #[test]
    fn small_entries_report_lru_container_and_arc_overhead_in_memory_slot() {
        let mgr = rizzdb_core::MemoryManager::new(64 << 20);
        let cache = BlockCache::new(32 << 20, mgr.slot(rizzdb_core::MemoryClass::Cache));
        let f = FileId(42);
        let count = 4_000u64;
        for i in 0..count {
            cache.insert_custom(f, i, 1, Arc::new([0u8; 64]), 64);
        }
        let payload = cache.used_bytes();
        let overhead = cache.overhead_bytes();
        let reported = mgr.used(rizzdb_core::MemoryClass::Cache);
        assert_eq!(payload, count * 64);
        assert!(
            overhead >= count * (ARC_CONTROL_BLOCK_BYTES + 80),
            "expected LruIndex + Arc overhead for {count} small entries, got {overhead}"
        );
        assert_eq!(reported, payload + overhead);

        cache.evict_all_of_file(f);
        assert_eq!(cache.used_bytes(), 0);
        assert_eq!(cache.overhead_bytes(), 0);
        assert_eq!(mgr.used(rizzdb_core::MemoryClass::Cache), 0);
    }

    #[test]
    fn tight_budget_small_entries_reclaim_keeps_cache_within_ceiling_and_unblocks_query() {
        let budget = 2u64 << 20;
        let mgr = rizzdb_core::MemoryManager::new(budget);
        let max_cache = mgr.dynamic_cache_ceiling();
        let arb = rizzdb_core::MemoryArbitrator::new(
            budget,
            rizzdb_core::DEFAULT_SLAB_BYTES,
            rizzdb_core::default_work_reserve(budget),
        );
        let cache = Arc::new(BlockCache::with_arbitrator(
            max_cache,
            arb,
            mgr.slot(rizzdb_core::MemoryClass::Cache),
        ));
        let weak_cache = Arc::downgrade(&cache);
        let weak_mgr = Arc::downgrade(&mgr);
        mgr.set_reclaim_hook(Arc::new(move || {
            if let (Some(c), Some(m)) = (weak_cache.upgrade(), weak_mgr.upgrade()) {
                c.set_effective_capacity(m.cache_target(max_cache, 0));
            }
        }));

        let f = FileId(99);
        for i in 0..30_000u64 {
            cache.insert_custom(f, i, 1, Arc::new([0u8; 64]), 64);
        }

        let used_cache = mgr.used(rizzdb_core::MemoryClass::Cache);
        assert_eq!(used_cache, cache.used_bytes() + cache.overhead_bytes());
        assert!(
            used_cache <= max_cache,
            "MemoryClass::Cache ({used_cache}) breached dynamic_cache_ceiling ({max_cache})"
        );
        assert!(
            cache.stats().blocks > 1000,
            "cache should stay warmly populated under steady-state eviction: {:?}",
            cache.stats()
        );

        // 1-byte Query reservation MUST succeed immediately without OOM lockout.
        let q1 = mgr.reserve_hard(rizzdb_core::MemoryClass::Query, 1);
        assert!(q1.is_ok(), "1-byte Query reservation failed: {q1:?}");
        drop(q1);

        // Larger Query reservation exceeding the 10% work_reserve (~204 KiB) while within the
        // per-class Query cap (256 KiB) MUST trigger cache reclaim and succeed.
        let q_big = mgr.reserve_hard(rizzdb_core::MemoryClass::Query, 240 * 1024);
        assert!(
            q_big.is_ok(),
            "240 KiB Query reservation should succeed via cache reclaim: {q_big:?}"
        );
        assert!(
            mgr.used(rizzdb_core::MemoryClass::Cache) <= cache.capacity(),
            "reclaimed cache must stay within shrunken capacity"
        );
        drop(q_big);

        cache.set_effective_capacity(max_cache / 2);
        assert!(mgr.used(rizzdb_core::MemoryClass::Cache) <= max_cache / 2);
    }

    #[test]
    fn zero_capacity_and_zero_charge_entries_never_leak_overhead() {
        // Verify min_non_empty_container_bytes is a sound lower bound for a 1-entry LruIndex.
        let mut single = LruIndex::<Key, Entry>::new();
        single.insert((FileId(0), 0, 0), Entry::Block(block(1)), 1);
        assert!(
            LruIndex::<Key, Entry>::min_non_empty_container_bytes()
                <= single.container_heap_bytes()
        );

        // 1. Zero-capacity cache rejects charge == 0 entries completely.
        let mgr = rizzdb_core::MemoryManager::new(1 << 20);
        let zero_cache = BlockCache::with_shards(0, 1, mgr.slot(rizzdb_core::MemoryClass::Cache));
        for i in 0..1_000u64 {
            zero_cache.insert_custom(FileId(1), i, 1, Arc::new(()), 0);
            zero_cache.insert_meta(FileId(1), i, 2, Arc::new(()), 0);
        }
        assert_eq!(zero_cache.stats().blocks, 0);
        assert_eq!(zero_cache.stats().meta_entries, 0);
        assert_eq!(zero_cache.used_bytes(), 0);
        assert_eq!(zero_cache.overhead_bytes(), 0);
        assert_eq!(mgr.used(rizzdb_core::MemoryClass::Cache), 0);
        drop(zero_cache);

        // 2. Non-zero capacity bounds charge == 0 entries by overhead, and set_effective_capacity(0)
        //    evicts all of them leaving 0 blocks, 0 overhead, and 0 MemoryClass::Cache.
        let cache = BlockCache::with_shards(4096, 1, mgr.slot(rizzdb_core::MemoryClass::Cache));
        for i in 0..500u64 {
            cache.insert_custom(FileId(2), i, 1, Arc::new(()), 0);
        }
        assert!(mgr.used(rizzdb_core::MemoryClass::Cache) <= 4096);
        assert!(cache.stats().blocks > 0);
        cache.set_effective_capacity(0);
        assert_eq!(cache.stats().blocks, 0);
        assert_eq!(cache.used_bytes(), 0);
        assert_eq!(cache.overhead_bytes(), 0);
        assert_eq!(mgr.used(rizzdb_core::MemoryClass::Cache), 0);

        // 3. Direct LruIndex::evict_to(0) evicts charge == 0 entries and frees containers.
        let mut lru = LruIndex::<u64, ()>::new();
        for i in 0..100u64 {
            lru.insert(i, (), 0);
        }
        assert_eq!(lru.len(), 100);
        let evicted = lru.evict_to(0);
        assert_eq!(evicted.len(), 100);
        assert!(lru.is_empty());
        assert_eq!(lru.container_heap_bytes(), 0);
    }

    #[test]
    fn shrink_compacts_sparse_lru_arenas_and_preserves_hot_working_set() {
        let mgr = rizzdb_core::MemoryManager::new(64 << 20);
        let cache = BlockCache::with_shards(32 << 20, 1, mgr.slot(rizzdb_core::MemoryClass::Cache));
        let total = 40_000u64;
        for i in 0..total {
            cache.insert_custom(FileId(9), i, 1, Arc::new(i), 8);
        }
        let peak_mem = mgr.used(rizzdb_core::MemoryClass::Cache);
        assert!(
            peak_mem > 4 << 20,
            "expected >4 MiB peak container+entry memory, got {peak_mem}"
        );

        let shrunk_cap = 64 * 1024u64;
        cache.set_effective_capacity(shrunk_cap);
        assert!(
            mgr.used(rizzdb_core::MemoryClass::Cache) <= shrunk_cap,
            "used={} > cap={}",
            mgr.used(rizzdb_core::MemoryClass::Cache),
            shrunk_cap
        );
        assert!(
            cache.stats().blocks > 100,
            "compaction must preserve hot working set instead of flushing to 0 (blocks={})",
            cache.stats().blocks
        );
        // Most recently inserted entry must still hit in cache.
        assert!(cache.get_custom::<u64>(FileId(9), total - 1, 1).is_some());
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use crate::memtable::sync::check_model;

    #[test]
    fn loom_block_cache_concurrent_miss_insert_evict_and_shrink() {
        check_model(
            "block_cache_concurrent_miss_insert_evict_and_shrink",
            2,
            4,
            || {
                let b0 = super::tests::block(4);
                let b1 = super::tests::block(4);
                let c = charge(&b0);
                let ov = super::tests::test_shard_overhead(2);
                let slot =
                    rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache);
                let cache = loom::sync::Arc::new(BlockCache::with_shards(2 * c + ov, 1, slot));

                let c1 = loom::sync::Arc::clone(&cache);
                let reader_inserter = loom::thread::spawn(move || {
                    if c1.get(FileId(1), 0).is_none() {
                        c1.insert(FileId(1), 0, b0);
                    }
                    if c1.get(FileId(2), 0).is_none() {
                        c1.insert(FileId(2), 0, b1);
                    }
                });

                let c2 = loom::sync::Arc::clone(&cache);
                let evictor_and_shrinker = loom::thread::spawn(move || {
                    c2.set_effective_capacity(c + ov);
                    c2.evict_file(FileId(1), [(0, 0)]);
                });

                reader_inserter.join().unwrap();
                evictor_and_shrinker.join().unwrap();

                let s = cache.stats();
                assert_eq!(cache.capacity(), c + ov);
                assert!(
                    s.bytes + cache.overhead_bytes() <= c + ov && s.blocks <= 1,
                    "cache exceeded shrunk effective capacity: {s:?} vs {}",
                    c + ov
                );
                assert_eq!(s.bytes, s.blocks * c, "exact shard byte accounting: {s:?}");
            },
        );
    }
}
