---
id: ISS-fee0
title: "Wrong results: join filter pushdown after DROP COLUMN, delete-only commit into dropped table, and 10x Decimal scale corruption in CASE/COALESCE"
status: done
priority: P0
milestone: MS-0019
depends: []
split-from: ISS-w2e6
created: 2026-12-09
closed: 2026-12-09
---

# ISS-fee0 — Wrong results: join filter pushdown after DROP COLUMN, delete-only commit into dropped table, and 10x Decimal scale corruption in CASE/COALESCE

## Goal

Fix three reproduced P0 relational/type wrong-result defects from Fable
([findings D1, D2](../reviews/2026-12-09-fable.md)) and Carbon
([findings D4, D8.4](../reviews/2026-12-09-carbon.md)) (the JSON float-text parity finding B2
moved to `ISS-zdnj` together with the other `JsonShredded`/`JsonBitmap` defects):

- **D1 / Carbon D4:** after `ALTER TABLE … DROP COLUMN`, `push_down_predicates` in
  `crates/rizzdb-query/src/rewrite.rs` pushes join-output positional indices directly into
  `TableScan.filters`, which reads them as physical `ColumnId` storage slots — filtering the wrong
  column (`WHERE a.z = 5` returns the row with `y = 5`, or 0 rows).
- **D2:** a delete-only transaction commits into a table dropped concurrently (`txn/commit.rs`
  skips `Delete` in the catalog recheck).
- **Carbon D8.4:** mixed-scale `Decimal` branches in `CASE` / `COALESCE` across both `vec_expr.rs`
  and `expr_eval.rs` (e.g. `DECIMAL(10, 1) '1.5'` vs `DECIMAL(10, 2) '1.50'`) skip common-scale
  coercion; in release builds `Column::push` silently reinterprets `units = 150` under `scale = 1`
  as `15.0` (10× silent data corruption).

When this closes: join predicates after `DROP COLUMN` remap live positions to physical `ColumnId`s,
delete-only transactions conflict on a concurrently dropped table, `CASE`/`COALESCE` coerce or
reject mixed-scale `Decimal`s safely in both debug and release builds, and fast-tier regression
tests prove all three cases.

## Outcome

Fixed all three P0 wrong-result defects:

- **D1 / Carbon D4 (join filter pushdown after `DROP COLUMN`):** generalized `shift_columns` into `remap_columns` and added `push_positional_predicates` in `crates/rizzdb-query/src/rewrite.rs` so predicates pushed from `Filter -> Join` or `Join.filter` remap 0-based join-output positions to physical `TableDef` `ColumnId`s (via `projection` or `def.live_columns()`) when landing on a `TableScan`, while recursing in positional space across nested joins.
- **D2 (delete-only commit into dropped table):** updated `crates/rizzdb-txn/src/txn/commit.rs` so `store.catalog.table_def(latest, t)?` is checked for every written table (including delete-only transactions) when `latest != snapshot.catalog_version`, rejecting commits into concurrently dropped tables with `Error::UnknownTable`.
- **Carbon D8.4 (10× `Decimal` scale corruption in `CASE`/`COALESCE`):** added checked widening `Decimal::rescale`, `DataType::common_type`, and `Value::coerce_to_type` at the `ADR-0026` dispatch boundary (`crates/rizzdb-core/src/types.rs`), and added `reconcile_result_columns` / `reconcile_sort_keys` in `crates/rizzdb-query/src/sql/expr_eval.rs` (wired into `apply_post_ops_with_keys` and `rows_to_result_set` across both `expr_eval.rs` and `fts_pushdown.rs`) so mixed-scale `Decimal`s widen losslessly, 18-digit overflows return `InvalidValue`, and incompatible branch types return `InvalidQuery`.
- **Verification:** added `join_filter_pushdown_after_drop_column`, `delete_only_txn_into_concurrently_dropped_table_fails`, and `case_and_coalesce_mixed_decimal_scales_reconcile_safely`; `scripts/check-closeout.py --changed` passed all 1,470 affected CI tests plus `fmt`, `records check`, `xtask check-disallowed`, and `clippy`.
