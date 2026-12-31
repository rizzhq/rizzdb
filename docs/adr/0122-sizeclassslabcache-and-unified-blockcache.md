# ADR-0122 — SizeClassSlabCache and unified BlockCache/RowCache sharded LRU

- **Status:** accepted
- **Created:** 2026-12-28
- **Amends:** [ADR-0014](0014-lsm-row-store.md), [ADR-0034](0034-column-run-format-v2-and-no-merge-scan.md), [ADR-0118](0118-offline-cargo-kani-formal-verification-scope-and.md)
- **Related:** [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md), [ADR-0091](0091-move-lsm-authority-into-rizzdb-store-and-make.md), [ADR-0121](0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)

## Context

`BlockCache` (`crates/rizzdb-lsm/src/cache.rs`) and `RowCache`
(`crates/rizzdb-store/src/lsm/row_cache.rs`) maintained two duplicated 16-shard intrusive LRU
implementations (a 272-shingle DRY clone pair), `RowCache` dropped evicted/removed `Row` payloads
while holding shard mutexes, and raw block/chunk/metadata/segment/row byte caching lacked a
physical-slab cache backed by `MemoryArbitrator` ([ADR-0121](0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)) capable of avoiding per-entry heap
allocations and compaction copies under heavy concurrent pin/eviction churn.

## Decision

1. **Pure `no_std` bitmapped slot-class kernel (`crates/rizzdb-core/src/memory/slab_bitmap.rs`):**
   - `SlabSlotBitmap` partitions each `128 KiB` physical cache `Slab` into one of five power-of-two
     slot size classes (`4 KiB`, `8 KiB`, `16 KiB`, `32 KiB`, `64 KiB` — 32, 16, 8, 4, or 2 slots
     per slab) tracked by a single `u32` free bitmap (`trailing_zeros` O(1) allocation/free, zero
     heap allocations, zero compaction copies).
   - Verified directly by unbounded `cargo kani` induction (`kani_slab_slot_bitmap_and_pin_invariants`)
     in `crates/rizzdb-core/src/verify_kani.rs`.
2. **Production `SizeClassSlabCache` (`crates/rizzdb-lsm/src/slab_cache/{mod.rs,shard.rs}`):**
   - Sharded byte cache (up to 32 shards, auto-sized so each shard holds all 5 size classes on small
     budgets) over `MemoryArbitrator` 128 KiB `Slab`s (`Arc<Slab>`), with intrusive O(1) per-class
     free-slab lists and an O(1) empty-unpinned-slab list for instant cross-class reformatting
     during workload phase shifts (`4K -> 16K -> 48K -> 4K`).
   - Bounded `Large` overflow tier (`len > 64 KiB`, capped at half the shard target when the shard
     holds `>= 2` slabs) storing refcounted `Arc<[u8]>`.
   - Zero-copy pinned reads outside shard locks (`SlabPin: Deref<Target = [u8]> + Send + Sync`):
     pinning unlinks the slab from its free-slab list and hands out a `SlabSlice` (`Arc<Slab>` +
     offset/len) or `Arc<[u8]>`; `SlabPin::drop` drops the refcounted payload **before** re-locking
     the shard to decrement `pin_count` and re-link the slab, keeping `Arc::get_mut` 100% safe with
     zero `unsafe` code.
   - `evict_namespace` for per-file (`FileId`) and per-table (`TableId`) invalidation (marking
     pinned entries `evict_on_unpin`), `0xFF` debug poisoning (`cfg(debug_assertions)`) on slot
     free and slab reformat, clamped non-zero shard targets (`>= 1`), and strict unlock-before-free
     (`DeferredDrops`) for all evicted `Large` buffers, retired metadata tables, and returned
     `Slab`s.
3. **Unified `LruIndex<K, V>` for `BlockCache` and `RowCache`:**
   - Extract a single shared intrusive O(1) `LruIndex<K, V>` in
     `crates/rizzdb-lsm/src/slab_cache/lru.rs` whose `insert`, `remove`, `remove_where`, and
     `evict_to` methods return replaced/removed/evicted values to be dropped **outside** the shard
     mutex.
   - Both `BlockCache` and `RowCache` delegate their sharded LRU storage to `LruIndex`, eliminating
     the 272-shingle DRY clone pair and fixing `RowCache`'s drop-inside-lock defect.
   - `BlockCache` embeds an `Arc<SizeClassSlabCache>` backed by `MemoryManager::arbitrator()` (wired
     in `LsmEnv::with_config`) so `evict_all_of_file` and `set_effective_capacity` coordinate both
     tiers atomically under `MemoryManager`'s dynamic cache target.

## Alternatives considered

- **Log-structured arena (LSA) compaction:** suffers multi-hundred-microsecond P99 tail spikes under
  8-thread pin-stress when copying live bytes across slabs. Fixed power-of-two size classes with
  whole-slab cross-class reformatting keep P99 `< 50 us` with zero steady-state byte copies.
- **Decode `Row` from serialized slab bytes on every `RowCache::get()`:** adds per-hit heap
  allocations and regresses warm point-read latency versus cloning `Arc<[Value]>`; sharing
  `LruIndex` with unlock-before-free preserves point-read performance while `SizeClassSlabCache`
  serves raw byte payloads (`DataBlock`, `ColumnChunk`, `RunMeta`, `SegmentBlock`, `RowEntry`).

## Consequences

- Cuts `alloc_count` by `>= 25×` on raw block/chunk/row byte caching at `>= 95%` hit-rate parity
  and `< 50 us` 8-thread pin-stress P99.
- Eliminates the `cache.rs <-> row_cache.rs` DRY clone pair and `RowCache` drop-inside-lock defect.

## Amendments

### 2026-12-31

Hardened `SlabShard::insert`, `DeferredDrops`, and `BlockCache` dual-tier capacity coordination:

- **Two-stage `SlabShard::insert`:** Backing preparation acquires physical backing (`PreparedBacking`
  for inline slabs or fallibly allocated `Large` buffers) and completes all `shrink_to_target` /
  `reset_empty_metadata` calls **before** allocating any `EntryId`; post-eviction verification
  re-checks fallible container `try_reserve` capacities and `sync_meta_charge` (rolling back
  `PreparedBacking` on failure without mutating `entries` or `index`); the final commit stage then
  infallibly allocates `EntryId`, writes the slot, and links MRU.
- **Stack-inline `DeferredDrops`:** Replaced heap-allocated overflow nodes in `DeferredDrops` with
  fixed inline arrays (8 slabs, 8 large entries, plus an inline reset `SlabShard`) and fallible
  `try_reserve` overflow fallback.
- **Unified `BlockCache` capacity coordination:** `BlockCache::with_shards` shares its
  `MemorySlot`'s `MemoryManager::arbitrator()` ([ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md),
  [ADR-0121](0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)), and
  `BlockCache::set_effective_capacity` shrinks `LruIndex` shards first before bounding
  `SizeClassSlabCache` to the remaining capacity.
