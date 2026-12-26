---
id: IS-4k3q
title: "Fix core TrackedVec amortized reclaim, txn-core savepoint key_refs, and exec-core Kernel/PreAggJoin/DML metering"
status: done
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-4k3q — Fix core TrackedVec amortized reclaim, txn-core savepoint key_refs, and exec-core Kernel/PreAggJoin/DML metering

## Goal

Close all 5 P1 findings surfaced by the Round 3 independent blind BARS re-audit across `core`,
`txn-core`, and `exec-core`:

1. **`core` (1 P1):**
   - Compute the actual amortized capacity delta `(new_cap - old_cap) * size_of::<T>()` in
     `TrackedVec::try_reserve` / `try_reserve_or_full` (`crates/rizzdb-core/src/memory/alloc.rs`)
     and pass it to `try_reclaim_for` and `budget_error` so soft-process-limit cache reclamation
     fires reliably on `try_push` / `try_extend_from_slice` / `try_resize` doubling.
2. **`txn-core` (1 P1):**
   - Fix `Txn::record_key_ref` (`crates/rizzdb-txn/src/txn/mod.rs`) under active savepoints to
     enforce `MAX_TXN_KEY_REFS_PER_INDEX` overflow promotion (including on `release_savepoint`),
     charge actual `key.as_bytes().len()` + `UndoEntry::KeyRefAdded` bytes to `undo_bytes` and
     `write_mem_guard`, and preserve exact `undo_bytes` when `spill_with_savepoints` retains
     `KeyRefAdded` entries.
3. **`exec-core` (3 P1):**
   - Meter `Kernel` dense lane arrays (`counts`, `sums`, `spill`) in
     `crates/rizzdb-exec/src/kernels.rs` and `aggregator.rs` against `self.mem` during `grow` /
     `rebase`, returning `KernelOutcome::Spill` when reservation fails.
   - Stream or meter Stage-2 dimension fetches in `PreAggJoin::run_top_n`
     (`crates/rizzdb-exec/src/pre_agg_join/mod.rs`) instead of accumulating unmetered
     `out_batches: Vec<ResultBatch>` for up to `4,096` wide rows.
   - Meter `changed_rows` in `Update::run` and `parent_changes`/`targets`/`fk_rows` in
     `Insert::run` (`crates/rizzdb-exec/src/dml.rs`) against `QueryMemoryPool` (`Reservation`).

## References

- `refs/datafusion/datafusion/execution/src/memory_pool/pool.rs`,
  `refs/duckdb/src/execution/operator/aggregate/physical_hash_aggregate.cpp`.

## Outcome

Closed all 5 P1 findings surfaced by the Round 3 blind BARS re-audit across `core`, `txn-core`,
and `exec-core`:

- **`core`:** Added `TrackedVec::reserve_growth_bytes` (`crates/rizzdb-core/src/memory/alloc.rs`)
  matching `RawVec` amortized doubling so `try_reserve`, `try_reserve_exact`, and
  `try_reserve_or_full` pass the actual capacity delta to `try_reclaim_for` and `budget_error`.
- **`txn-core`:** Added `key_refs_bytes` tracking and `promote_key_ref_overflow`
  (`crates/rizzdb-txn/src/txn/mod.rs`) so `record_key_ref` enforces `MAX_TXN_KEY_REFS_PER_INDEX`
  and `TxnSpill` memory limits even under active savepoints, charges exact key + `KeyRefAdded`
  undo bytes, and preserves retained `KeyRefAdded` `undo_bytes` across `spill_with_savepoints`,
  `compact_top_undo`, and `rollback_to`.
- **`exec-core`:** Added `Meter::try_charge` / `Meter::release` (`meter.rs`) and metered `Kernel`
  dense lane-array allocations across `new`, `grow`, `rebase`, and `merge_kernel` (`kernels.rs`,
  `aggregator.rs`) with clean spill fallback; converted `PreAggJoin::run_top_n` Stage-2 dimension
  probes (`pre_agg_join/mod.rs`) to a lazy streaming `TopNStage2Iter` with adaptive batch sizing
  and metered `match_dim_rows`/`probe_dim_rows`; and metered `Update::run` `changed_rows` and
  `Insert::run` `fk_rows`/`parent_changes`/`targets` (`dml.rs`) against `QueryMemoryPool`.

Verified with 3 new regression test suites (`rizzdb-core`, `rizzdb-txn`, `rizzdb-query::fast`)
and full `scripts/check-closeout.py --pre-push` (`16/16` build + `7/7` run steps).


