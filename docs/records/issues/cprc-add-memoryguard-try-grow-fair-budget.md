---
id: IS-cprc
title: "Add MemoryGuard::try_grow, fair_budget ConsumerGuard, and bounded TxnSpill/maintenance brakes"
status: done
priority: P1
milestone: MS-0047
depends: [IS-eq89]
created: 2026-12-24
adrs: [ADR-0113]
closed: 2026-12-25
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

## Behavior

- **`MemoryManager` consumer registration (`ConsumerGuard`) & `fair_budget`:**
  - `MemoryManager` maintains `active_consumers: [AtomicUsize; MemoryClass::COUNT]` (using
    `loom::sync::atomic::AtomicUsize` under `#[cfg(loom)]`).
  - `MemoryManager::register_consumer(&self, class) -> ConsumerGuard` increments
    `active_consumers[class]` (`AcqRel`) and decrements on `Drop` (`AcqRel`).
  - `MemoryManager::fair_budget(&self, class, min_bytes) -> u64` returns `u64::MAX` when
    `share(class) == u64::MAX`, else `(share(class) / active.max(1)).max(min_bytes.min(share(class)))`.
- **Bounded guard growth (`MemoryGuard::try_grow` / `try_resize`):**
  - `MemoryGuard::try_grow(&mut self, delta: u64) -> bool` checks `checked_add(delta)`, calls
    `try_claim_bounded(self.class, delta)` (with one cache-reclaim retry for `MemoryClass::Cache`),
    and updates `self.bytes` only on success.
  - `MemoryGuard::try_resize(&mut self, new_bytes: u64) -> bool` delegates growth to `try_grow`
    and shrinking to `shrink`.
  - Unconditional `reserve_tracked` / `grow_tracked` / `resize_tracked` are renamed to
    `reserve_mandatory` / `grow_mandatory` / `resize_mandatory` and reserved strictly for audited
    startup/recovery or deadlock-avoidance paths.
- **`TxnSpill` shared-share spill brake:**
  - `TxnMutableState` registers a `TxnSpill` `ConsumerGuard` lazily on the first write and drops
    it on commit, rollback, `rollback_to_fresh_snapshot`, or `Txn` drop (preventing idle
    transactions from hoarding `fair_budget`).
  - `Txn::maybe_spill_before` bounds `write_mem_guard` via `try_grow`/`try_resize` and triggers
    immediate spill when projected bytes reach `fair_budget` (capped by `write_set_spill_bytes`)
    or when `try_grow` fails; if spilling cannot free space (staged DDL, empty in-memory write
    set, or non-spillable state exceeding the class/global share), it returns
    `Error::MemoryBudgetExceeded`.
  - `IdSpillBuffer` and `RowSpillBuffer` each register a `TxnSpill` `ConsumerGuard`, size their
    spill threshold from `fair_budget`, reserve via `try_resize`, release their in-memory buffer
    capacity on spill, and fail with `Error::MemoryBudgetExceeded` if a single item cannot fit.
  - `Txn::prepare_for_staged_ddl` reserves materialized bytes via `try_resize` and fails cleanly
    with `Error::MemoryBudgetExceeded` if the `TxnSpill` share cannot hold them.
- **`MaintenanceRecovery` fair chunking:**
  - Active `FlushJob`, `Compaction`, `ChunkedL0Builder`, and bulk-load jobs register
    `MaintenanceRecovery` `ConsumerGuard`s for the lifetime of the job and size `cluster_bytes`
    and sort/index buffers from `fair_budget`.
  - Live flush, compaction, and bulk-load reserve via `try_reserve` (adapting buffer size down to
    `remaining` when contended; background tasks yield `Busy` when peers saturate the share; sole
    flush/compaction fallback avoids deadlock on tiny budgets; startup WAL replay uses
    `reserve_mandatory`).

## Tests

- `crates/rizzdb-core/src/memory/mod.rs`: unit tests for `ConsumerGuard` / `fair_budget`,
  `MemoryGuard::try_grow` / `try_resize` (class cap, global cap, cache reclaim, simulated OOM,
  zero drift on drop) + Loom tests (`loom_consumer_guard_and_try_grow`).
- `crates/rizzdb-txn/src/txn/mod.rs`: concurrent multi-transaction spill brake test proving
  multiple active writers share `TxnSpill` without exceeding budget, spill earlier under
  concurrency, fail cleanly with `MemoryBudgetExceeded` under staged DDL or oversized single
  writes, and drop to 0 active consumers & 0 used bytes on completion.
- `crates/rizzdb-store/src/lsm/tests.rs` (or `flush.rs`/`compact.rs`): unit test verifying
  `MaintenanceRecovery` `ConsumerGuard` dynamically scales `effective_cluster_bytes` across
  concurrent maintenance jobs and releases cleanly.
- Workspace `--pre-push` suite + Loom tests on `rizzdb-core`.

## Outcome

- Added lock-free `ConsumerGuard` / `MemoryManager::{register_consumer, active_consumers, fair_budget, budget_exceeded_error}` and `MemoryGuard::{try_grow, try_resize}` in `crates/rizzdb-core/src/memory/mod.rs` (re-exported from `rizzdb-core`), and renamed `reserve_tracked` / `grow_tracked` / `resize_tracked` to `reserve_mandatory` / `grow_mandatory` / `resize_mandatory`.
- Replaced unconditional `TxnSpill` accounting with lazy `ConsumerGuard` registration and bounded `try_resize` spill brakes across `Txn::maybe_spill_before`, `Txn::prepare_for_staged_ddl`, `Txn::rollback_to`, `IdSpillBuffer`, and `RowSpillBuffer` (`crates/rizzdb-txn/src/txn/{mod.rs,spill.rs,ddl.rs,commit.rs}`).
- Registered active `MaintenanceRecovery` `ConsumerGuard`s and dynamic `fair_budget` sizing + `try_reserve` brakes across `FlushJob`, `Compaction`, `BulkLoad`, and `ChunkedL0Builder` (`crates/rizzdb-store/src/lsm/{flush.rs,compact.rs,durable.rs,chunked.rs}`), with wakeup-safe `Busy` yielding in `crates/rizzdb-txn/src/maintenance.rs` and `flush_locked_mandatory` for post-WAL-sequence publish.
- Completed an independent fresh-agent concurrency review and resolved all 8 findings + 2 polish items (eliminating `Busy` mutual-yield livelock/lost wakeup, post-WAL-sequence `fail_allocations` poisoning, `prepare_for_staged_ddl` rollback drift, post-spill TOCTOU shrink, `rollback_to` guard drift, unclamped `shrunk_cluster`, `IdSpillBuffer` slice sub-chunking / `ConsumerGuard` release before callbacks, and multi-index/keyless reservation mismatches).
- Verified 6/6 `rizzdb-core` Loom tests (`loom_consumer_guard_concurrent_register_drop_zero_drift`, `loom_memory_guard_try_grow_enforces_share_zero_drift`, and existing Loom tests) and full `scripts/check-closeout.py --pre-push` (21/21 green).


