# Memory Management & I/O

## At a Glance

RizzDB enforces **bounded resident memory** without an aborting global allocator cap, and
**deterministic, fault-injectable I/O** without letting engine crates call `std::fs`, OS clocks, or
`RandomState`.

One lock-free **`SharedMemoryLedger`** coordinates all seven `MemoryClass`es, per-collection Rust
1.100 `Allocator` wrappers (`Tracked*`/`Accounting*`), and 128 KiB physical `Slab`s managed by
**`MemoryArbitrator`**. Under idle load, caches expand up to 90% of budget; under query/write load,
`MemoryArbitrator` reclaims cache slabs immediately (`0 ns` rise latency) with 50 ms / 3/4 downward
hysteresis. On the I/O side, `Vfs`, one unified bounded **`FilePool`**, and closure-scoped
**`io_uring` `IoBatch`** over `WorkSlab`s share one code path across Linux, portable `pread`, and
deterministic simulation (`SimVfs`).

```mermaid
flowchart TB
    ledger["SharedMemoryLedger\n(single atomic total_used <= total_budget)"]
    ledger --> d1["1. Non-arb non-cache\nWriteBuffer, Query, IndexDelta,\nResidentMeta, TxnSpill, Maint"]
    ledger --> d2["2. Arb non-cache slabs\nWorkSlab (QueryWork, WriteBuffer,\nIoBatch read buffers)"]
    ledger --> d3["3. Non-arb caches\nBlockCache LruIndex + RowCache"]
    ledger --> d4["4. Arb cache slabs\nSizeClassSlabCache\n(4..64 KiB slots + Large)"]
    arb["MemoryArbitrator\n(128 KiB Slabs, Kani-verified)"] --> d2
    arb --> d4
    d1 -. "reclaim_hook\n(non-reentrant)" .-> d3
    d2 -. "0 ns shrink /\n50 ms hysteresis" .-> d4
```

### Core Invariants

1. **Four pairwise-disjoint byte domains:** Every live engine byte belongs to exactly one ledger
   domain — `total_used == (1) + (2) + (3) + (4)` with signed `AtomicI64` counters (zero
   double-counting, zero lock ranks on reserve/drop).
2. **Unlock-before-free & zero-reentrancy reclaim:** Evicted slabs, cached values, and `FilePool`
   handles always drop *outside* shard locks; cache reclamation serializes via `reclaim_owner` +
   `reclaim_cv` and never runs inside `CommitSection`.
3. **Only two audited `unsafe` modules workspace-wide:**
   [`crates/rizzdb-core/src/memory/alloc.rs`](../../crates/rizzdb-core/src/memory/alloc.rs) and
   [`crates/rizzdb-log/src/vfs/io_uring.rs`](../../crates/rizzdb-log/src/vfs/io_uring.rs) (enforced
   by `xtask`).
4. **One bounded `FilePool`:** All `.run`, `.seg`, `.blb`, and temp spill readers share one
   `Arc<FilePool>` (`DEFAULT_MAX_OPEN_RUNS = 512`), calling `forget` before unlink.
5. **Post-fsyncgate safety & deterministic seams:** Engine crates never touch OS fs/clocks/RNG
   directly; WAL `fdatasync` `EIO` poisons the engine immediately (`CommitOutcomeUnknown`) and never
   retries `fsync` on the same FD.

### Code Map

| Crate | Responsibility | Key Entry Points |
| --- | --- | --- |
| `rizzdb-core` | `MemoryManager`, `SharedMemoryLedger`, `MemoryArbitrator`, `Allocator` wrappers, `FxMap` | [`memory/mod.rs`](../../crates/rizzdb-core/src/memory/mod.rs), [`ledger.rs`](../../crates/rizzdb-core/src/memory/ledger.rs), [`arbitrator.rs`](../../crates/rizzdb-core/src/memory/arbitrator.rs), [`alloc.rs`](../../crates/rizzdb-core/src/memory/alloc.rs), [`slab_bitmap.rs`](../../crates/rizzdb-core/src/memory/slab_bitmap.rs) |
| `rizzdb-log` | `Vfs`, `SimVfs`, `FilePool`, `IoBatch` (`io_uring` + `pread` `ReadPool`) | [`file_pool.rs`](../../crates/rizzdb-log/src/file_pool.rs), [`vfs/batch.rs`](../../crates/rizzdb-log/src/vfs/batch.rs), [`vfs/io_uring.rs`](../../crates/rizzdb-log/src/vfs/io_uring.rs) |
| `rizzdb-lsm` | `SizeClassSlabCache`, intrusive `LruIndex`, `BlockCache` | [`slab_cache/`](../../crates/rizzdb-lsm/src/slab_cache/), [`cache.rs`](../../crates/rizzdb-lsm/src/cache.rs) |
| `rizzdb-server` | Cgroup auto-sizing, 3-tier memory-pressure watchdog, `/metrics` | [`system.rs`](../../crates/rizzdb-server/src/system.rs), [`pressure.rs`](../../crates/rizzdb-server/src/pressure.rs) |

*Related specs:* [architecture.md](architecture.md) · [storage-and-wal.md](storage-and-wal.md) ·
[indexes-and-segments.md](indexes-and-segments.md) ·
[server-and-security.md](server-and-security.md) · [testing.md](testing.md)

---

## 1. Deterministic I/O, Time & Concurrency Seams

Engine crates never call `std::fs`, OS clocks, `RandomState`, or raw thread spawning directly
(enforced by [`clippy.toml`](../../clippy.toml) and `cargo xtask check-disallowed`;
[ADR-0011](../adr/0011-deterministic-io-and-simulation.md),
[ADR-0050](../adr/0050-minimal-runtime-dependency-surface-and-optional.md)). All implementations
enroll in `REGULATED_TRAITS` and `FORWARDING_WRAPPERS`
([ADR-0119](../adr/0119-automated-trait-conformance-registry-wrapper.md)).

| Seam | Production Implementation | Simulation / Verification Implementation |
| --- | --- | --- |
| `Vfs` / `VfsFile` / `VfsReadFile` (`rizzdb-log`) | `StdVfs` (`pread` `ReadPool` + Linux `io_uring` `IoBatch`, `create_preallocated`, `open_confined_backup_dir`, `open_read_only`) | `SimVfs` (512-byte torn sectors, unsynced-dir loss, bit rot, `ENOSPC`, `SimBatchFaults`), `ReadOnlyOverlayVfs` (metered CoW offline verify) |
| `Clock` (`rizzdb-sync`) | Monotonic `StdClock` | `SimClock` (advances only on quiescence), `SimHaltClock` (`before_wait` fast-forward when `SimVfs::halted()`) |
| `Executor` (`rizzdb-txn`) | `WorkerPool` / `ThreadExecutor` | `SeededExecutor` (single-thread seeded stepping), `SimExecutor` (`--cfg shuttle` fibers + `QuiescentScheduler` + `SimNetwork`) |
| Sync primitives (`rizzdb-sync`) | `std::sync` (`EngineMutex`, `EngineCondvar`) | `loom` (weak memory orderings), `--cfg shuttle` (PCT full-engine scheduling, `RIZZDB_SEED`) |

- **Post-fsyncgate durability (`StdVfs`):** `StdVfs::create_preallocated` writes real zero blocks
  rather than sparse `ftruncate`. On any `EIO` from `fdatasync`/`fsync` during a WAL commit, the
  engine returns `Error::CommitOutcomeUnknown`, **never** retries `fsync` on the same descriptor
  (safe against Linux `PG_dirty` clearing), immediately poisons (`Error::Poisoned`), and recovers
  cleanly on reopen. `StdVfs::open_confined_backup_dir` confines backup paths via
  descriptor-relative open
  ([ADR-0105](../adr/0105-security-invariants-trust-boundaries-pre-auth.md)).
- **Deterministic entropy & hash seeding:** `StdVfs::random_u64` and `SimVfs::new_ephemeral()` use
  OS CSPRNG (`getrandom`), while `SimVfs::new(seed)` is purely deterministic.
  `EngineInner::from_parts` draws one 128-bit `hash_seed: (u64, u64)` from `Vfs::random_u64()`; each
  statement derives its own seed via domain-separated `sip_hash_13(engine_seed, stmt_nonce)`
  (`AtomicU64`), propagating through `Resources::hash_seed` for bit-identical simulated hash
  iteration order.

---

## 2. Unified `MemoryManager` & `SharedMemoryLedger`

One `MemoryManager` per engine ([`memory/mod.rs`](../../crates/rizzdb-core/src/memory/mod.rs),
[`ledger.rs`](../../crates/rizzdb-core/src/memory/ledger.rs)) coordinates seven `MemoryClass`es
(`MemoryShares::from_budget(total_budget)` sums to `16/16 = 100%`) and the physical slab arbitrator
over one lock-free `SharedMemoryLedger`
([ADR-0088](../adr/0088-unified-memorymanager-for-engine-query-txn-spill.md),
[ADR-0121](../adr/0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)).

| `MemoryClass` | Default Share | Primary Consumers | Backpressure Mechanism |
| --- | --- | --- | --- |
| `Cache` | `6/16` (37.5%, expands to 90%) | `BlockCache` (`SizeClassSlabCache` + `LruIndex`), `RowCache` | Dynamic hysteresis shrink + LRU eviction |
| `WriteBuffer` | `3/16` (18.75%) | Active/frozen LSM memtables, `KeyLog`, index backfill sort buffers | Writer slowdown + flush stall |
| `IndexDelta` | `2/16` (12.5%) | Derived-index active/frozen signed deltas (`Bitmap`, `JsonBitmap`, `Fulltext`) | Delta freeze + flush stall |
| `Query` | `2/16` (12.5%, or `query_memory_limit`) | `QueryMemoryPool`, operators, portals, `COPY`, `TrackedTlsConn` | Operator spill or `Error::MemoryBudgetExceeded` |
| `ResidentMeta` | `1/16` (6.25%) | Pinned run metadata, `ConflictTable`, `.seg` directories | Eager `ConflictTable` pruning + L0 compaction |
| `TxnSpill` | `1/16` (6.25%) | Write sets, `IdSpillBuffer`, `RowSpillBuffer`, row-lock entries | Shared `TxnSpill` spill trigger ([ADR-0081](../adr/0081-large-transactions-are-wal-chunks-with-a-commit.md)) |
| `MaintenanceRecovery` | `1/16` (6.25%) | `FlushJob`, `Compaction`, `BulkKeySorter`, WAL replay buffers | Fair-share buffer scaling + `ConsumerGuard` |

<details>
<summary>Four disjoint domains, lock-free guards & reclamation rules</summary>

- **Disjoint accounting:** (1) `used[c]` for `c != Cache`, (2) `arb_non_cache_used` (`WorkSlab` for
  `QueryWork` + `WriteBuffer`, exposed in `MemorySnapshot::slab_non_cache_used`), (3)
  `non_arb_cache_used` (`BlockCache` `LruIndex` + `RowCache`), and (4)
  `CacheSlab + CacheMeta + CacheLarge` in `SizeClassSlabCache`. `used[Cache] = (3) + (4)`,
  `non_cache_used() = (1) + (2)`, `total_used = (1) + (2) + (3) + (4)` under one atomic
  `total_used <= total_budget` CAS gate (also honoring `fail_allocations`, `oom_failpoint`, and
  `soft_process_limit`). All counters (`used[]`, `total_used`, `MemorySlot::current`) are signed
  `AtomicI64` updated via unconditional `fetch_add`/`fetch_sub` (clamped `>= 0` on read).
- **Lock-free guards:** `MemoryGuard` (`try_grow`), `MemorySlot`, and `ConsumerGuard`
  (`fair_budget() = share(class) / active.max(1)`) use lock-free atomics only, safe in
  `CommitSection`, `Drop`, and `loom`/`shuttle` ([ADR-0019](../adr/0019-lock-hold-invariant.md)).
- **Reclamation & reservation tiers:** On `total_budget` or `soft_process_limit` pressure with
  evictable cache present, `try_reclaim_for_class` / `MemoryArbitrator` calls `reclaim_hook` outside
  accounting locks (guarded by `!in_commit_section()`), serialized via leaf `reclaim_owner` +
  `reclaim_cv` (same-thread re-entrancy returns immediately; over-share requests fail without
  evicting warm caches). `read_blob_metered`
  ([ADR-0089](../adr/0089-out-of-row-blob-storage-for-large-values.md)) and query/spill paths use
  `reserve_hard` / `try_claim_bounded`; `reserve_mandatory` is audited strictly for
  startup/recovery.

</details>

---

## 3. Per-Collection `Allocator` Wrappers & Memory Boundary

RizzDB uses Rust `1.100`'s `std::alloc::Allocator` trait
([`alloc.rs`](../../crates/rizzdb-core/src/memory/alloc.rs),
[`collections.rs`](../../crates/rizzdb-core/src/memory/collections.rs),
[`accounting_vec.rs`](../../crates/rizzdb-core/src/memory/accounting_vec.rs),
[`drift.rs`](../../crates/rizzdb-core/src/memory/drift.rs);
[ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)) across a **three-tier
boundary**:

| Tier | Scope | Accounting Mechanism |
| --- | --- | --- |
| **Tier 1 (`O(N)` data-proportional)** | Query buffers, caches, write buffers, index deltas, spill buffers | `Tracked*` / `Accounting*` / `WorkSlab` / `MemoryManager` with fallible growth or spill |
| **Tier 2 (input/concurrency-proportional)** | Wire frames, SQL AST/parser, prepared statements, portals, session state | Budget-scaled hard caps and `Limit` checks |
| **Tier 3 (`O(schema)`/`O(levels)` metadata)** | Catalog, plan shapes, fixed-level structs | Plain collections |

- **Audited `unsafe`:** Strictly confined to
  [`crates/rizzdb-core/src/memory/alloc.rs`](../../crates/rizzdb-core/src/memory/alloc.rs) (custom
  allocators + `TrackedUtf8::as_str`) and
  [`crates/rizzdb-log/src/vfs/io_uring.rs`](../../crates/rizzdb-log/src/vfs/io_uring.rs)
  (`sq.push`), with `SAFETY:` comments and zero unwind across allocator boundaries.
- **Static & drift enforcement:** [`memory_rules.rs`](../../tools/xtask/src/lint/memory_rules.rs)
  bans `MemoryManager::{unlimited,new}` and `QueryMemoryPool::new` in production, forbids
  `_ =>`/ident wildcards in `*_bytes` estimators, and flags unclamped dynamic allocations
  (`with_capacity`, `vec![x; n]`, `resize`, `reserve`) unless bounded or marked
  `// alloc-bounded: <reason>`. The `N`-vs-`4N` Drift Oracle asserts
  `delta_tracked >= 0.75 * delta_actual` and zero post-drop leak across all `DataType`s.

<details>
<summary>Allocator wrappers, calibrated third-party wrappers & telemetry</summary>

- **`AccountingAlloc` (`AccountingVec<T>`, `AccountingBuf`):** Delegates to `Global`, accounting
  exact `Layout::size()` deltas on `allocate`/`grow`/`shrink`/`deallocate` for
  `Cache`/`WriteBuffer`.
- **Private `BoundedAlloc`:** Lock-free `try_claim_lock_free` / `release_lock_free` (never locking
  or evicting inside `Allocator`), returning `Err(AllocError)` on cap breach. Exposed via fallible
  safe wrappers — `TrackedVec<T>`, `TrackedBuf`, `TrackedString`, `TrackedHashMap<K, V>`,
  `TrackedHashSet<K>` (fixed-seed `FxHasher::folded()` open addressing with OOM-safe rollback), and
  `TrackedArc<T>` — whose `try_reserve`/`try_push` invoke `Resources::try_reclaim_for` outside the
  allocator boundary before returning `Error::MemoryBudgetExceeded`
  ([ADR-0080](../adr/0080-explicit-query-context-one-memory-reservation.md)). Deterministic
  `FxMap`/`FxSet` ([`rizzdb-core/src/hash.rs`](../../crates/rizzdb-core/src/hash.rs)) replace
  `std::collections::HashMap`, `HashSet`, and `RandomState`.
- **Calibrated wrappers:** `TrackedRoaring`
  ([`tracked_roaring.rs`](../../crates/rizzdb-index/src/tracked_roaring.rs)) pairs `RoaringBitmap`
  with `MemoryGuard` driven by `roaring_heap_bytes` (`40 B` container slot × `1.25×` midpoint,
  halved `n_bytes_array_containers`, run/bitset stores — calibrated within `[0.80×, 1.35×]` under
  `CountingAlloc`) plus `validate_roaring_and_estimate_heap`. `TrackedTlsConn`
  ([`wire/mod.rs`](../../crates/rizzdb-server/src/wire/mod.rs)) reserves
  `TLS_CONN_ESTIMATED_BYTES = 7,680 B` against `MemoryClass::Query` before allocating
  `rustls::ServerConnection`.
- **Observability:** `CountingAlloc<A = System>` tracks live bytes, `alloc_count`, resettable
  `peak`, one-shot `set_cap`, and deterministic `set_fail_after(k)` OOM injection (installed in
  `rizzdb-server` and `rizzdb-bench`). `QueryAllocScope` + `QueryAllocPauseGuard` track per-query
  `alloc_bytes`/`alloc_count`/`peak_live_bytes` for `EXPLAIN ANALYZE`. `MemoryDriftTracker` tracks
  `(allocated - baseline) - reserved` with re-arming `DEFAULT_DRIFT_THRESHOLD_BYTES = 64 MiB`.

</details>

---

## 4. Dynamic Physical Slab `MemoryArbitrator`

`MemoryManager` embeds `Arc<MemoryArbitrator>`
([`arbitrator.rs`](../../crates/rizzdb-core/src/memory/arbitrator.rs)), managing fixed
`DEFAULT_SLAB_BYTES = 128 KiB` physical `Slab`s (`Box<[u8]>`, fallibly allocated via
`try_reserve_exact`, never resized;
[ADR-0121](../adr/0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)):

- **Ownership & gap-free transfers:** `SlabOwner` tracks `CacheSlab`, `QueryWork`, and
  `WriteBuffer`. RAII `WorkSlab`s back query operators, write buffers, and `IoBatch` reads;
  refcounted `SlabSlice` (`Arc<Slab> + offset/len`) gives zero-copy views outside locks.
  `WorkSlab::transfer_to`, `into_cache_slab`, and `claim_from_cache_slab` transfer accounting
  atomically at 100% occupancy.
- **Dynamic cache hysteresis:** Default `work_reserve` is `total_budget / 10` (10%), allowing idle
  caches to expand to `90%`. Rising non-cache pressure shrinks `cache_target` immediately (`0 ns`
  rise latency, yielding cache in `< 5 ms`); falling usage lowers `high_water` only when both `3/4`
  hysteresis (`actual == 0` or `actual < (high_water / 4) * 3` and
  `actual + slab_bytes <= high_water`) and `DEFAULT_RELEASE_DELAY_NANOS = 50 ms`
  (`MonotonicNanosHook` wired to `Clock`/`SimClock`) elapse.
- **Recycling & Kani proof:** `FreeSlabPool` recycles freed slabs under an O(1) leaf mutex capped at
  `max(total_budget / slab_bytes, 4)`, dropping excess slabs and `trim_free_list()` outside the
  mutex. All accounting runs directly on the `#![no_std]` `ArbitratorAccounting` kernel with
  disjoint `ExternalUsage { non_cache_bytes, cache_bytes }` — verified 1:1 by unbounded `cargo kani`
  induction in [`verify_kani.rs`](../../crates/rizzdb-core/src/verify_kani.rs)
  ([ADR-0118](../adr/0118-offline-cargo-kani-formal-verification-scope-and.md)).

---

## 5. `SizeClassSlabCache` & Unified `BlockCache` / `RowCache`

Raw storage byte caching and decoded LRU caching share two building blocks
([ADR-0122](../adr/0122-sizeclassslabcache-and-unified-blockcache.md),
[ADR-0014](../adr/0014-lsm-row-store.md)):

- **Bitmapped 128 KiB slab cache ([`slab_cache/`](../../crates/rizzdb-lsm/src/slab_cache/)):**
  `SlabSlotBitmap` ([`slab_bitmap.rs`](../../crates/rizzdb-core/src/memory/slab_bitmap.rs),
  Kani-verified) partitions each 128 KiB `Slab` into `NUM_SIZE_CLASSES = 5` power-of-two slot sizes
  (`4, 8, 16, 32, 64 KiB` — `32..=2` slots per slab) via one `u32` bitmap (`trailing_zeros` O(1)
  alloc/free, zero compaction copies). `SizeClassSlabCache` shards across up to
  `DEFAULT_SLAB_CACHE_SHARDS = 32` shards with per-class free lists, instant cross-class
  reformatting of empty unpinned slabs, and a bounded `Large` overflow tier (`len > 64 KiB`,
  `Arc<[u8]>`, capped at half the shard target when holding `>= 2` slabs).
- **Unified `LruIndex<K, V>`
  ([`slab_cache/lru.rs`](../../crates/rizzdb-lsm/src/slab_cache/lru.rs)):** Both 16-shard
  `BlockCache` ([`cache.rs`](../../crates/rizzdb-lsm/src/cache.rs): lazy `Block`, `CheckedChunk`,
  `Custom` `.seg` blocks, `Meta`) and `RowCache`
  ([`row_cache.rs`](../../crates/rizzdb-store/src/lsm/row_cache.rs)) use one intrusive O(1)
  `LruIndex` returning evicted values for drop outside locks. Both caches charge total shard memory
  (`payload + LruIndex::container_heap_bytes()`, matching `FxMap`'s 8-bucket `OpenTable` floor),
  pre-evict via `projected_insert_growth`, and run `LruIndex::compact_if_sparse()` (4× hysteresis
  without cloning keys) before/during eviction and on removals so shrinking a large shard reclaims
  dead arena memory while preserving the hot working set. `BlockCache` embeds
  `Arc<SizeClassSlabCache>` sharing `MemoryManager::arbitrator()`; `set_effective_capacity` shrinks
  `LruIndex` first and bounds `SizeClassSlabCache` to the remainder, while
  `available_cache_target_bytes` subtracts disjoint non-arbitrator cache bytes.

<details>
<summary>Zero-copy SlabPin, two-stage insert & unlock-before-free</summary>

- **Zero-copy `SlabPin`:** Pinning unlinks the slab from its free list and returns `SlabPin`
  (`Deref<Target = [u8]>`). `SlabPin::drop` drops its `Arc<Slab>`/`Arc<[u8]>` **before** re-locking
  the shard to decrement `pin_count` and re-link the slab, keeping `Arc::get_mut` safe with zero
  `unsafe`.
- **Two-stage `SlabShard::insert`:** Backing preparation (`PreparedBacking`) and evictions finish
  before allocating any `EntryId`; post-eviction verification checks fallible `try_reserve` and
  `sync_meta_charge` (enforcing `cache_target_with_ext`) before infallible commit. Evicted/retired
  payloads drop outside shard locks via stack-inline `DeferredDrops` (8 slabs + 8 large inline,
  fallible overflow). Debug builds poison freed/reformatted slots with `0xFF`; `evict_namespace`
  invalidates by `FileId` or `TableId` (`evict_on_unpin` if pinned).

</details>

---

## 6. Unified Bounded `FilePool`

`rizzdb_log::FilePool`
([`crates/rizzdb-log/src/file_pool.rs`](../../crates/rizzdb-log/src/file_pool.rs)) bounds open OS
read file descriptors engine-wide across `.run`, `.seg`, `.blb`, and temporary spill files
(`txn-spill-*.tmp`, `query-spill-*.tmp`;
[ADR-0106](../adr/0106-unified-bounded-filepool-shared-across-run-and.md)):

- **Unified keys & strict capacity:** Keyed by `FileKey::{Typed { id, kind }, Named(Arc<str>)}`
  under one `capacity` (`DEFAULT_MAX_OPEN_RUNS = 512`, tiny test cap `8`), sharded across
  `min(capacity, 16)` shards summing strictly to `capacity`. Open FDs never exceed `capacity` plus
  in-flight reads.
- **O(1) LRU & singleflight reopen:** Each shard keeps an intrusive doubly-linked list over
  `Vec<Node>` + `FxMap`. Concurrent misses coalesce on a per-shard `Condvar` with an RAII leader
  drop guard so `Vfs::open_read` and length checks (`expected_len` for `.run`/`.seg`;
  `get_unverified_len` for `.blb`; `get_named` for spills) run outside shard locks and panics never
  deadlock followers; evicted/forgotten `Arc<dyn VfsReadFile>` handles drop outside locks.
- **Wiring & retirement:** `RunFiles`, `SegmentFile::Pooled` (`SegmentCache::file_pool`),
  `VfsBlobReader::with_pool`, `ChunkedIndexSorter`
  ([`lsm/chunked.rs`](../../crates/rizzdb-store/src/lsm/chunked.rs)), and `rizzdb-txn` spill readers
  share one `Arc<FilePool>`, calling `pool.forget` / `pool.forget_named` before removal
  ([ADR-0036](../adr/0036-manifest-edit-log.md)). `cargo xtask health --check` ratchets
  `direct_vfs_handles` per subsystem.

---

## 7. Closure-Scoped `io_uring` `IoBatch` Over `WorkSlab`s

Multi-block, multi-file storage reads use closure-scoped batched I/O
([`batch.rs`](../../crates/rizzdb-log/src/vfs/batch.rs),
[`io_uring.rs`](../../crates/rizzdb-log/src/vfs/io_uring.rs);
[ADR-0123](../adr/0123-closure-scoped-io-uring-iobatch-over-workslabs.md)):

- **Borrow-checked `IoBatch` API:** `VfsReadFile::read_batch_unordered` accepts
  `&mut [IoReadSlot<'_>]` and `&mut dyn FnMut(usize, Result<usize>) -> ControlFlow<()>` returning
  `Result<IoBatchSummary>`, reading into caller-borrowed `&mut [u8]` slices with unordered
  completions. `read_batch_into_slabs` packs multi-run/multi-segment spans into caller-owned
  `WorkSlab`s with zero per-read `Vec<u8>` allocations (chunking waves above slab capacity; falling
  back to `read_at` for spans `> slab_bytes`). For `read_many`/`read_many_files`, `StdFile` keeps a
  lazy 16-thread `pread` `ReadPool` (caller participates to prevent deadlock).
- **`SimVfs` parity:** `SimVfs::set_batch_faults(SimBatchFaults)` deterministically injects
  reordered completions, short reads, `EAGAIN`/`EINTR` retries, and mid-batch
  `ControlFlow::Break(())`; `CheckedReadFile` and `ReadOnlyOverlayVfs` forward
  `read_batch_unordered`.

<details>
<summary>Linux io_uring probe, ring sizing & 2-CQE cancel-and-drain safety</summary>

- **Capability probe & fallback (pure-Rust `io-uring = "0.7"`):** Probes
  `IORING_SETUP_SINGLE_ISSUER | IORING_SETUP_DEFER_TASKRUN` (verifying `IORING_FEAT_NODROP` and
  submitting one `Nop` SQE to test kernel/seccomp policy), then basic `IoUring::new(128)`,
  permanently falling back to `pread` on `EPERM`/`ENOSYS`/`EMFILE`/non-Linux or re-entrant borrow.
- **Ring sizing & `IOSQE_ASYNC`:** `RING_ENTRIES = 128` (`CQ = 256`), `MAX_IN_FLIGHT = 64`
  (reserving half the ring for cancel SQEs). Sets `IOSQE_ASYNC` conditionally on buffered reads
  (`remaining > 4 || len >= ASYNC_SIZE_THRESHOLD`, `32 KiB`) to parallelize large reads without
  penalizing small page-cache hits.
- **Memory & FD safety:** `ActiveBatch::drop` enforces a **2-CQE cancel-and-drain barrier** on early
  `ControlFlow::Break(())` or unwind, issuing `IORING_OP_ASYNC_CANCEL` for every in-flight read and
  reaping both read and cancel CQEs before returning/unwinding. `user_data` encodes
  `(CANCEL_BIT | batch_gen | slot_gen | slot_idx)` with non-zero `batch_gen` and poison sentinel
  `0x5A5A_5A5A_5A5A_5A5A`. Two-phase bounded CQE drain (`CQE_DRAIN_BATCH = 64`) copies CQEs to a
  stack buffer and advances the CQ head (Phase A, infallible) before EOF disambiguation (`res == 0`
  verified via `pread`) and callbacks (Phase B), retrying `EINTR`/`EAGAIN`/`EBUSY` and resubmitting
  partial short reads. `StdFile`'s `FdDrainBarrier` (`AtomicUsize` + `Condvar`) blocks `Drop` until
  all in-flight SQEs complete.

</details>

---

## 8. Cgroup Auto-Sizing, Pressure Watchdog & Process Telemetry

Host/container adaptation and OS telemetry live strictly in `rizzdb-server`
([`system.rs`](../../crates/rizzdb-server/src/system.rs),
[`pressure.rs`](../../crates/rizzdb-server/src/pressure.rs)), keeping the engine core deterministic
([ADR-0011](../adr/0011-deterministic-io-and-simulation.md),
[ADR-0110](../adr/0110-event-driven-server-runtime-pre-auth.md)).

### Three-Tier Memory-Pressure Watchdog (`pressure.rs`)

Evaluates `effective_pressure = max(live_allocated_bytes, os_working_set_bytes)` against
`soft_memory_limit_bytes` with **5% downward hysteresis** on every tier:

| Tier | Enter / Exit | Action |
| --- | --- | --- |
| **1. Soft** | `>= 80%` / `< 75%` | Runs `MemoryManager::reclaim()` + `MemoryArbitrator::trim_free_list()` under `evict_cooldown` (`100 ms`) |
| **2. High** | `>= 90%` / `< 85%` | Rejects newly admitted queries (`53200`) while allowing `COMMIT`, `ROLLBACK`, `ROLLBACK TO SAVEPOINT`, `RELEASE SAVEPOINT`, `DEALLOCATE`, `DISCARD`, and `CLOSE ALL` to free locks/memory |
| **3. Critical** | `>= 100%` / `< 95%` | Cancels the single heaviest active query with `max(Statement::charged, QueryAllocStats::live_bytes) >= min_cancel_bytes` (`clamp(soft_limit / 16, 64 KiB, 1 MiB)`) via `CancelKind::MemoryPressure` (`53200`, [ADR-0125](../adr/0125-typed-queryerrorkind-cancelkind-and-single.md)) under `cancel_cooldown` (`250 ms`) |

<details>
<summary>Cgroup auto-sizing, working-set formula & /metrics export</summary>

- **Cgroup-aware CLI auto-sizing:** Detects
  `effective_memory = min(host_mem_total, cgroup_memory_limit)` (cgroup v2 `memory.max` ancestors or
  v1 `memory.limit_in_bytes` via `/proc/self/{cgroup,mountinfo}`) and
  `effective_cpus = min(host_cpus, cgroup_cpu_quota, cpuset_cpus)`. Applied in CLI only
  (`Server::start` stays deterministic): default `--memory-budget-mb` = `60%` of `effective_memory`
  (floor 32 MiB), `--soft-memory-limit-*` = `80%`, `--workers` =
  `floor(effective_cpus).clamp(1, 4)`; explicit flags always override.
- **Working-set formula:** Matches Kubernetes cAdvisor (never raw `memory.current` or `VmRSS`):
  cgroup v2 `memory.current - inactive_file` (fallback `anon + (kernel - slab_reclaimable)`), cgroup
  v1 `memory.usage_in_bytes - total_inactive_file` (fallback `total_rss`/`rss`), or non-cgroup Linux
  `RssAnon` from `/proc/self/status`.
- **Stateless Prometheus `/metrics` & `/metrics.json`:** Exports `process_*` (`start_time_seconds`,
  `cpu_{user_,system_,}seconds_total`, `resident_memory{_peak,}_bytes`, `{open,max}_fds`,
  `threads`), `rizzdb_runtime_{cpu_limit,memory_limit_bytes,cgroup_memory_bytes,info}`, 5 s-cached
  `data_dir` metrics via `rustix::fs::statvfs` (`rizzdb_storage_disk_{total,available}_bytes`,
  `rizzdb_storage_db_{total,data,wal,index,other}_bytes`, `rizzdb_storage_db_files`), per-class
  `rizzdb_memory_*` gauges (`used`, `peak`, `share`, `process_allocated_bytes`, `untracked_bytes`,
  `working_set_bytes`), and watchdog counters (`rizzdb_memory_pressure_level`,
  `rizzdb_memory_pressure_{evictions,rejections,cancellations}_total`). No mutable CPU % deltas or
  history ring buffers exist.

</details>
