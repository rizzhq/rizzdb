# ADR-0088 — Unified MemoryManager for engine, query, txn-spill, and recovery budgets

- **Status:** accepted
- **Created:** 2026-12-17
- **Amended by:** [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md), [ADR-0121](0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)
- **Related:** [ADR-0014](0014-lsm-row-store.md), [ADR-0017](0017-conflict-table-and-two-horizons.md), [ADR-0080](0080-explicit-query-context-one-memory-reservation.md), [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0122](0122-sizeclassslabcache-and-unified-blockcache.md)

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

- **Global tracking `#[global_allocator]`:** Rejected in [Query Execution](../internals/query-execution.md); couples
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

*Current specification:* [Memory & I/O](../internals/memory-and-io.md).

## Amendments

### 2026-12-24 — [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)

Routes per-collection allocations through Rust 1.100 `Allocator` wrappers (`TrackedVec`/`TrackedBuf`/`AccountingVec`) and pairs `MemoryManager` with `MemoryDriftTracker` verification.

### 2026-12-29 — [ADR-0121](0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)

Unifies `MemoryManager` and physical slab `MemoryArbitrator` accounting so cache expansion and spill reservations share one physical memory ceiling.
