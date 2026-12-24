---
id: IS-cprc
title: "Add MemoryGuard::try_grow, fair_budget ConsumerGuard, and bounded TxnSpill/maintenance brakes"
status: planned
priority: P1
milestone: MS-0047
depends: [IS-eq89]
created: 2026-12-24
adrs: [ADR-0113]
---

# IS-cprc — Add MemoryGuard::try_grow, fair_budget ConsumerGuard, and bounded TxnSpill/maintenance brakes

## Goal

Replace unconditional accounting (`reserve_tracked` / `resize_tracked`) with lock-free backpressure
and spill brakes across `TxnSpill` and `MaintenanceRecovery` (`ADR-0113`, grounded in
`refs/duckdb/src/include/duckdb/storage/buffer/buffer_pool.hpp` and
`refs/datafusion/datafusion/execution/src/memory_pool/mod.rs`):

1. **`MemoryGuard::try_grow(&mut self, delta: u64) -> bool`:** enforce `try_claim_bounded` on
   existing RAII guards so callers receive a clean lock-free signal when their class share or
   global `total_budget` is exhausted (no locks, no I/O inside `MemoryManager`).
2. **Lock-free `ConsumerGuard` / `fair_budget`:** add
   `MemoryManager::register_consumer(class) -> ConsumerGuard` tracking active consumers per
   `MemoryClass` with a single `AtomicUsize` (decremented on `Drop`) and exposing
   `fair_budget() = share(class) / active.max(1)` (floored at a small minimum so work stays
   clearable).
3. **`TxnSpill` shared-share spill brake:** register each writing `Txn` as a `TxnSpill` consumer
   and replace unconditional `write_mem_guard.resize_tracked(...)` + fixed local
   `scaled_buffer_cap(..., 32, ...)` with `write_mem_guard.try_grow(delta)` bounded by
   `fair_budget()`. When `try_grow` returns `false` (whether from one large transaction or many
   concurrent transactions), immediately trigger `spill_mem` and release the guard; if spilling is
   impossible (e.g. staged DDL or single oversized write), fail with
   `Error::MemoryBudgetExceeded`.
4. **`MaintenanceRecovery` fair chunking & `reserve_mandatory`:** register active flush,
   compaction, and bulk-load jobs as `MaintenanceRecovery` consumers so their cluster/sort buffer
   caps scale dynamically to `fair_budget()` (instead of `K` concurrent jobs multiplying
   `1/16`), and rename `reserve_tracked` / `grow_tracked` / `resize_tracked` to
   `reserve_mandatory` / `grow_mandatory` / `resize_mandatory` reserved strictly for audited
   startup/recovery paths.
5. **Verification:** concurrent multi-transaction spill tests and Loom tests proving zero drift
   and bounded `TxnSpill` + `MaintenanceRecovery` usage under concurrent load.
