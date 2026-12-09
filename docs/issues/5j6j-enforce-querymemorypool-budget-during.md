---
id: ISS-5j6j
title: "Enforce QueryMemoryPool budget during SparseGroups::fold in rizzdb-query"
status: done
priority: P0
milestone: MS-0018
depends: []
split-from: ISS-jqcp
created: 2026-12-09
closed: 2026-12-09
---

# ISS-5j6j — Enforce QueryMemoryPool budget during SparseGroups::fold in rizzdb-query

## Goal

During `ISS-jqcp`'s independent architecture review, we found a resource-bound defect in
`crates/rizzdb-query/src/aggregate.rs`:

- `SparseGroups::fold` (`crates/rizzdb-query/src/aggregate.rs:343–518`, used for wide-span 1-key
  `Int64` `GROUP BY` with `COUNT`/`SUM`/`AVG` when keys span more than `MAX_SPAN = 65,536`)
  allocates and grows `SparseSlot0`/`SparseSlot1`/`SparseSlot2` vectors and `SparseGroups::Many`
  hash maps across the entire table scan **without calling `crate::budget::charge(...)`**.
- During batch streaming (`exec.rs:743–745`, `vec_expr.rs:1738–1740`), `crate::budget::check()?`
  sees `0` bytes charged on every batch. On a large table with high-cardinality integer group keys,
  a query running under a tight `QueryMemoryPool` can allocate hundreds of MiB (OOM-killing a
  512 MiB container) before `finish_sparse_columns()` (`aggregate.rs:1819,1848,1903,1983`) ever
  charges the pool and `QueryMemoryPool::run`'s trailing `check()?` rejects it.
- Separately, `Aggregator::new_group` (`aggregate.rs:775`) charges a fixed `GROUP_BYTES` per group
  without accounting for `Text` key string bytes (unlike `distinct.rs:830`, which charges
  `VALUE_BYTES + s.len()`), allowing long string group keys to under-report memory usage.

When this issue closes:
- `SparseGroups` charges `crate::budget` incrementally as new groups/table capacity are allocated
  during `fold`, so `crate::budget::check()?` terminates an over-budget wide-span `GROUP BY` at the
  batch boundary where it crosses the limit instead of after scanning the entire table.
- `Aggregator::new_group` (or its `Text` key insertion sites) accounts for `Text` key payload bytes
  in `QueryMemoryPool`.
- Unit/integration tests prove that a wide-span `Int64` `GROUP BY` and a long-`Text` `GROUP BY`
  fail early with `Error::MemoryBudgetExceeded` under a small `QueryMemoryPool` without scanning
  the full table or exceeding the bounded memory envelope.

## Behavior

- Added `charged: usize` tracking and `SparseGroups::charge_to` in
  `crates/rizzdb-query/src/aggregate.rs`:
  - `SparseGroups` now charges `crate::budget` before initial slot table allocation (`1024` slots),
    before every doubling in `grow_zero`/`grow_one`/`grow_two`, after each 64-row chunk in `fold`
    (`len * GROUP_BYTES`), and before inserting each new group in `SparseGroups::Many`.
  - If any charge exceeds the `QueryMemoryPool` limit, `SparseGroups` stops allocating and returns
    early so the streaming batch-boundary `crate::budget::check()?` aborts the scan immediately.
  - `merge_kernel()` and `finish_sparse_columns()` charge only the positive delta above
    `SparseGroups::charged()` (avoiding double-charging) and call `crate::budget::check()?` before
    allocating output columns.
- Updated `Aggregator::new_group` in `crates/rizzdb-query/src/aggregate.rs` to add variable-length
  key payload lengths (`Text`, `Json`, `Bytes`) to `GROUP_BYTES` on every new group insertion.

## Tests

- `crates/rizzdb-query/tests/fast/streaming.rs`:
  - `sparse_int64_group_by_enforces_memory_budget_mid_scan`: verifies all four `SparseGroups`
    variants (`Zero`, `One`, `Two`, `Many`) abort early (`<= 5` of 50 batches) with
    `Error::MemoryBudgetExceeded` under a 128 KiB `QueryMemoryPool`, release the pool to `0` on
    error, and produce exact results when under budget.
  - `long_text_group_by_enforces_memory_budget_mid_scan`: verifies 4 KiB `Text` group keys charge
    their payload bytes and abort early (`<= 20` of 200 batches) with `Error::MemoryBudgetExceeded`.

## Outcome

Closed the `QueryMemoryPool` enforcement gap for both wide-span `Int64` `SparseGroups` and
variable-length `Text`/`Json`/`Bytes` group keys. Verified locally with
`scripts/check-closeout.py --pre-push` (1,522/1,522 fast-tier tests, fmt, clippy, xtask, records).
No ADR change needed (enforces existing query memory budget contract).

