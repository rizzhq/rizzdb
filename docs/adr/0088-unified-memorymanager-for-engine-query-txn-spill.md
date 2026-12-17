---
id: ADR-0088
title: "Unified MemoryManager for engine, query, txn-spill, and recovery budgets"
status: accepted
created: 2026-12-17
issues: [ISS-yerh]
---

# ADR-0088 — Unified MemoryManager for engine, query, txn-spill, and recovery budgets

## Context

RizzDB previously enforced memory limits through three uncoordinated mechanisms:
`LsmConfig::memory_budget` (`ADR-0014`, reconciling caches against resident metadata/index/conflict
bytes), `QueryMemoryPool` (`ADR-0080`, metering SQL operators, portals, and `COPY`), and local
constants for transaction write-set spill buffers (`ADR-0081`), `BulkKeySorter`, WAL replay, and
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

- **Global tracking `#[global_allocator]`:** Rejected in `ADR-0045` and `ADR-0064`; couples
  per-engine limits to process-wide state, breaks multi-instance isolation and `loom`/`shuttle`
  schedules, and cannot separate evictable caches from mandatory working memory.
- **Per-subsystem static fractions of `memory_budget`:** Wastes cache capacity during read-heavy
  workloads and still fails when multiple transient subsystems overlap.

## Consequences

- New buffer-heavy subsystems (such as index storage in `MS-0040` or parallel query operators)
  register one `MemoryClass` guard/slot and automatically coordinate with caches and the engine
  ceiling without inventing local caps.
- `EngineMetrics::memory` and Prometheus `rizzdb_memory_*` gauges expose per-class live usage,
  peaks, and reclaim counts.
- Exact allocator overhead (such as multi-arena glibc retention across process lifetime) remains
  outside logical byte accounting (`ADR-0045`); scaling tests verify O(1) live heap via
  `stats_alloc` across `N` vs `4*N` rows.
