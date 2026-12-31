# ADR-0088 — Unified MemoryManager for engine, query, txn-spill, and recovery budgets

- **Status:** accepted
- **Created:** 2026-12-17
- **Amends:** [ADR-0014](0014-lsm-row-store.md), [ADR-0017](0017-conflict-table-and-two-horizons.md), [ADR-0064](0064-by-construction-decode-bounds-execctx-memory.md), [ADR-0080](0080-explicit-query-context-one-memory-reservation.md), [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md)
- **Amended by:** [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md), [ADR-0121](0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)
- **Related:** [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0120](0120-server-cgroup-aware-resource-auto-sizing-and.md), [ADR-0122](0122-sizeclassslabcache-and-unified-blockcache.md)

## Context

RizzDB previously enforced memory limits through three uncoordinated mechanisms:
`LsmConfig::memory_budget` ([ADR-0014](0014-lsm-row-store.md), reconciling caches against resident metadata/index/conflict
bytes), `QueryMemoryPool` ([ADR-0080](0080-explicit-query-context-one-memory-reservation.md), metering SQL operators, portals, and `COPY`), and local
constants for transaction write-set spill buffers ([ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md)), `BulkKeySorter`, WAL replay, and
flush/compaction cluster buffers. Because these budgets did not coordinate against one engine
ceiling, overlapping workloads (such as large chunked DML with active background compaction, WAL
replay, or concurrent queries) could stack caches and working buffers past `memory_budget`.

## Decision

1. **One `MemoryManager` per engine in `rizzdb-core`:** `rizzdb_core::MemoryManager` tracks live
   and peak bytes across six lock-free atomic classes (`MemoryClass`):
   - `Cache` (`BlockCache` + `RowCache`, evictable),
   - `WriteBuffer` (LSM active/frozen memtables, `KeyLog`, online index backfill sort buffers),
   - `ResidentMeta` (pinned run metadata, `ConflictTable`, attached bitmap/FTS/JSON index stores),
   - `TxnSpill` (in-memory transaction write sets, `IdSpillBuffer`, `RowSpillBuffer`),
   - `Query` (`QueryMemoryPool` statements, portals, `COPY`, and metered row-lock entries),
   - `MaintenanceRecovery` (`FlushJob`, `Compaction`, `BulkKeySorter`, WAL replay segment buffers).
2. **Lock-free accounting and `CommitSection`-safe reclamation:** Counters and RAII handles
   (`MemoryGuard`, `MemorySlot`) use lock-free atomics with zero lock rank, so any layer
   (including `CommitSection`, `Drop`, and `loom`/`shuttle` schedules) can update usage in O(1).
   `LsmEnv` registers a `Weak<LsmEnv>` reclaim hook guarded by `!in_commit_section()` that
   reconciles `RowCache` and `BlockCache` capacities whenever non-cache pressure grows.
3. **Unified cache target and scaled working buffers:** Non-write-buffer pressure (`ResidentMeta +
   TxnSpill + Query + MaintenanceRecovery`) shares the `total_budget - cache_bytes -
   write_buffer_bytes` base slice; excess pressure shrinks `RowCache` and `BlockCache` first and
   spills any remaining overage into `effective_write_buffer_bytes` (floored at `memtable_bytes`).
   `QueryMemoryPool::with_manager` enforces both `query_memory_limit` and `total_budget`,
   triggering cache reclamation before returning `MemoryBudgetExceeded`. Transient buffers
   (`write_set_spill_bytes`, `cluster_bytes`, `BulkKeySorter`, multi-run read-ahead spans) scale
   against `MemoryManager` instead of fixed constants, and recovery replay reserves a
   `MaintenanceRecovery` guard in place of an ad-hoc cache fraction.

## Alternatives considered

- **Global tracking `#[global_allocator]`:** Rejected in [ADR-0064](0064-by-construction-decode-bounds-execctx-memory.md); couples
  per-engine limits to process-wide state, breaks multi-instance isolation and `loom`/`shuttle`
  schedules, and cannot separate evictable caches from mandatory working memory.
- **Per-subsystem static fractions of `memory_budget`:** Wastes cache capacity during read-heavy
  workloads and still fails when multiple transient subsystems overlap.

## Consequences

- New buffer-heavy subsystems (such as segmented index storage or parallel query operators)
  register one `MemoryClass` guard/slot and automatically coordinate with caches and the engine
  ceiling without inventing local caps.
- `EngineMetrics::memory` and Prometheus `rizzdb_memory_*` gauges expose per-class live usage,
  peaks, and reclaim counts.
- Exact allocator overhead (such as multi-arena glibc retention across process lifetime) remains
  outside logical byte accounting; scaling tests verify O(1) live heap via
  `stats_alloc` across `N` vs `4*N` rows.

## Amendments

### 2026-12-18

Replaced cross-class cache/write-buffer shrinking with fixed per-component shares (`MemoryShares`):

- `MemoryClass` gains `IndexDelta` for active and frozen derived index deltas (`BitmapSegmentStore`,
  `JsonBitmapStore`, `FtsStore`), removing double-counting into `WriteBuffer` and `ResidentMeta`.
- `MemoryShares::from_budget(total)` partitions `total_budget` across the four primary shares
  (`Cache = 50%`, `WriteBuffer = 25%`, `IndexDelta = 12.5%`, `Query = 12.5%`, with explicit
  override when `DatabaseConfig::query_memory_limit` or `EngineConfig::memory_shares` is set) and
  sets explicit caps for auxiliary classes (`ResidentMeta`, `TxnSpill`, `MaintenanceRecovery`).
- No component absorbs another's overage: `BlockCache`, `RowCache`, and `WriteBuffer` keep their
  fixed shares regardless of pressure in other classes. `try_claim_bounded`, `try_reserve`, and
  `reserve_hard` enforce the requested class's own fixed share atomically via CAS.
- Each share enforces its cap via its own mechanism: LRU eviction (`Cache`), writer slowdown and
  flush stall (`WriteBuffer` and `IndexDelta`), `MemoryBudgetExceeded` error (`Query`, later spill
  trigger), and eager `ConflictTable` pruning plus L0 compaction pressure (`ResidentMeta`).
- `MemorySnapshot` and Prometheus/JSON metrics expose each class's fixed `share` alongside live
  `used` and `peak`.

### 2026-12-23

Hardened `MemoryManager` accounting against concurrent drift and global over-commitment:

- **Signed `AtomicI64` counters:** `used[COUNT]`, `total_used`, and `MemorySlot::current` are
  stored as signed `AtomicI64` and clamped to `>= 0` only on read. `sub_bytes` uses unconditional
  `fetch_sub` (never `saturating_sub`), eliminating lost subtractions when concurrent
  `MemorySlot::set` / `add` / `sub` calls interleave.
- **100% partition across all 7 classes:** `MemoryShares::from_budget(total)` partitions
  `total_budget` cleanly across all seven classes so their sum never exceeds `total_budget`:
  `Cache = 37.5%` (`6/16`), `WriteBuffer = 18.75%` (`3/16`), `IndexDelta = 12.5%` (`2/16`),
  `Query = 12.5%` (`2/16`), `ResidentMeta = 6.25%` (`1/16`), `TxnSpill = 6.25%` (`1/16`), and
  `MaintenanceRecovery = 6.25%` (`1/16`).
- **Hard global cap in `try_claim_bounded`:** bounded reservations enforce both the class share
  (`used(class) + bytes <= share(class)`) and the engine-wide ceiling
  (`total_used + bytes <= total_budget`) atomically, rolling back on contention or cap breach.
- **Blob & overlay metering:** `VfsBlobReader` (`read_blob_metered`) meters out-of-row blob decode
  buffers (and honors simulated OOM via `fail_allocations`), and `ReadOnlyOverlayVfs` meters
  copy-on-write overlay file buffers via a `MemorySlot`.

### 2026-12-28

Adopted dynamic physical slab cache arbitration ([ADR-0121](0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)): `MemoryManager` embeds a lock-free
128 KiB `MemoryArbitrator` so evictable caches (`MemoryClass::Cache`) opportunistically expand up
to `90%` (`total_budget - total_budget / 10`) when non-cache classes are idle and yield memory
immediately when non-cache pressure rises, governed by `3/4` hysteresis and a monotonic release
delay (`Clock` / `SimClock`). Non-cache classes (`WriteBuffer`, `IndexDelta`, `Query`,
`ResidentMeta`, `TxnSpill`, `MaintenanceRecovery`) retain their `MemoryShares` backpressure caps
and `total_budget` enforcement; bounded reservations now reclaim expanded cache capacity before
rejecting on `total_budget`.

### 2026-12-24 — [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)

Integrates Rust 1.100 `Allocator` containers, `ConsumerGuard` fair-share brakes, exhaustive `*_bytes` estimators, and `xtask` bans on `MemoryManager::unlimited`.

### 2026-12-31

Unified `MemoryManager` and `MemoryArbitrator` ([ADR-0121](0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)) onto a single lock-free atomic
`SharedMemoryLedger` (`crates/rizzdb-core/src/memory/ledger.rs`), eliminating independent global
budget ceilings across class reservations and physical 128 KiB slabs:

- All live engine allocations are partitioned into four pairwise-disjoint byte domains under one
  atomic `total_used <= total_budget` CAS gate (also honoring `fail_allocations`, `oom_failpoint`,
  and `soft_process_limit` ([ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md))):
  non-arbitrator non-cache classes (`c != Cache`), arbitrator non-cache slabs (`WorkSlab` +
  `WriteBuffer` slabs, exposed via `MemorySnapshot::slab_non_cache_used`), non-arbitrator caches
  (`BlockCache` `LruIndex` + `RowCache`), and arbitrator slab-cache buckets (`CacheSlab + CacheMeta +
  CacheLarge`).
- `MemoryClass::Cache` tracks the sum of non-arbitrator and arbitrator cache bytes, while
  `MemoryManager::non_cache_used()` sums non-cache class allocations and non-cache physical slabs
  additively without consuming fixed `MemoryShares::query` per-operator caps.
- When a `WorkSlab` or `WriteBuffer` slab claim hits `total_budget` or `soft_process_limit` while
  evictable cache capacity exists, `MemoryArbitrator` invokes the shared `reclaim_hook` outside its
  accounting mutex before rejecting.
