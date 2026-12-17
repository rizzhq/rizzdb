---
id: ISS-yerh
title: "Unify engine, query, txn-spill, and recovery memory accounting under one MemoryManager"
status: planned
priority: P2
depends: []
created: 2026-12-17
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

