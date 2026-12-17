---
id: ISS-yerh
title: "Unify engine, query, txn-spill, and recovery memory accounting under one MemoryManager"
status: done
priority: P2
depends: []
created: 2026-12-17
adrs: [ADR-0088]
closed: 2026-12-17
---

# ISS-yerh — Unify engine, query, txn-spill, and recovery memory accounting under one MemoryManager

## Goal

RizzDB currently manages memory through three separate mechanisms that do not coordinate against
one total engine ceiling:

1. `LsmConfig::memory_budget` (`ADR-0014`: `BlockCache`, `RowCache`, LSM write buffers, and
   resident metadata reconciled via `reconcile_memory_budget`),
2. `QueryMemoryPool` (`query_memory_limit` for SQL operators and `RowLockTable` reservations),
3. Unaccounted side buffers with local constants: transaction write-set spill buffers
   (`write_set_spill_bytes` using hand-tuned entry overhead constants), WAL replay segment buffers
   (`32 MiB`) and ad-hoc recovery cache caps (`block_cache / 4`), and `FlushJob`/`CompactJob`
   cluster buffers (`cluster_bytes = 8 MiB`).

Any new buffer-heavy subsystem (such as index storage in `MS-0040` or parallel query operators)
can therefore grow process RSS outside `memory_budget` until caught by a benchmark or OOM.

When this issue closes:
- A single `MemoryManager` (in `rizzdb-core`, documented by a new/amended ADR) accounts for
  categorized reservations (`Cache`, `WriteBuffer`, `ResidentMeta`, `TxnSpill`, `Query`,
  `MaintenanceRecovery`) under one configured budget, dynamically shrinking caches or triggering
  spill/backpressure when total usage approaches the ceiling.
- Ad-hoc caps (such as the fixed recovery cache fraction and manual spill overhead estimates)
  are replaced by reservations against `MemoryManager`.
- `stats_alloc` scaling tests (`N` vs `4*N` rows under a tight budget) cover chunked DML,
  recovery replay, compaction, online index builds, and columnar scans, asserting sublinear/O(1)
  live heap growth relative to row count.

## Outcome

- Added lock-free atomic `MemoryManager` (`MemoryClass`: `Cache`, `WriteBuffer`, `ResidentMeta`,
  `TxnSpill`, `Query`, `MaintenanceRecovery`, `MemoryGuard`, `MemorySlot`, `MemorySnapshot`, and
  non-reentrant `ReclaimHook`) in `crates/rizzdb-core/src/memory.rs` (`ADR-0088`).
- Wired `LsmEnv`, `BlockCache` (O(1) `used_bytes` gauge), `RowCache`, `StorageCounters`,
  `EngineInner::effective_write_buffer_bytes` / `reconcile_memory_budget`, `FlushJob`,
  `Compaction`, `BulkKeySorter`, WAL recovery replay, `Txn` write-set / `IdSpillBuffer` /
  `RowSpillBuffer`, `QueryMemoryPool::with_manager` (`rizzdb` + `rizzdb-server`), and Prometheus
  `rizzdb_memory_*` metrics under one per-engine `MemoryManager`.
- Replaced ad-hoc fixed constants (`cluster_bytes`, `BulkKeySorter` buffer, `write_set_spill_bytes`,
  WAL replay cache fraction, multi-run `RunCursor`/`EntriesSource` read-ahead spans) with
  budget-scaled caps and guards; fixed isolated compaction/GC cursors and bulk DML `multi_get`
  reads so one-shot/superseded reads bypass `BlockCache` insertion while still serving warm hits,
  and fixed `LsmColumnScan` `scan_keeps` table-byte estimates for compressed runs.
- Expanded `crates/rizzdb-txn/tests/chunked_memory_bound.rs` (`stats_alloc`, `N` vs `4*N` rows)
  to cover all five workloads (chunked DML, WAL recovery replay, LSM compaction, online ordered
  index build, and columnar scan) asserting O(1) live heap growth and zero leaked reservations.
- Local release measurement (`rizzdb-experiment chunked-dml` on default glibc): `2M rows / 64 MiB`
  dropped from `>105 MiB` to `65.9 MiB` (`58.5–59.4 MiB` during `UPDATE`, update time `-11.4%`);
  `4M rows / 256 MiB` peaked at `96.0 MiB` (`85.6–88.1 MiB` during `UPDATE`).


