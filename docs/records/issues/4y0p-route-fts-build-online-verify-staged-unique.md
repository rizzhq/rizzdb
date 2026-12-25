---
id: IS-4y0p
title: "Route FTS build, online verify, staged unique index, txn spill, and VfsBlobReader through MemoryManager and FilePool"
status: planned
priority: P1
milestone: MS-0049
depends: []
created: 2026-12-25
---

# IS-4y0p — Route FTS build, online verify, staged unique index, txn spill, and VfsBlobReader through MemoryManager and FilePool

## Goal

Eliminate the remaining `MemoryManager`, `FilePool`, and cancellation bypasses across `seg-orch`,
`txn-core`, and `log` ([`2026-12-25-bars-baseline.md`](../reviews/2026-12-25-bars-baseline.md),
Findings #5, #10, #12):

1. **`seg-orch` (Finding #5):** Route parallel FTS base builds (`crates/rizzdb-txn/src/fts.rs:564-565`)
   and derived `.seg` base builders through `MemoryManager` (`MemoryClass::MaintenanceRecovery` via
   `ConsumerGuard`/`fair_budget`), replace the throwaway per-blob `MemoryManager::new(256 MiB)` in
   `crates/rizzdb-txn/src/verify/cross.rs:255` with the engine's `MemoryManager`, and add a
   tight-budget `StatsAlloc` test for derived/FTS base builds.
2. **`txn-core` (Finding #10):** Meter `staged_unique_existing` in `crates/rizzdb-txn/src/txn/ddl.rs:803-890`
   through `MemoryManager` (`TxnSpill`) with `check_cancel()` in the full-table scan loop, and
   route `crates/rizzdb-txn/src/txn/spill.rs` read handles through `FilePool` (or a shared engine
   spill-FD budget) with concurrent multi-txn spill/unique-index budget tests.
3. **`log` (Finding #12):** Route `VfsBlobReader` (`crates/rizzdb-log/src/blob.rs:489,654-658`)
   through `FilePool`, length-check `read_at` slices before indexing (`blob.rs:333,369,503,554`),
   and guard `StdVfs` `ReadPool` (`vfs.rs:752-776`) against worker unwind deadlocks.

## References

- `docs/records/reviews/2026-12-25-bars-baseline.md` (Findings #5, #10, #12).
