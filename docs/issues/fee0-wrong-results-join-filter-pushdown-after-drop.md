---
id: ISS-fee0
title: "Wrong results: join filter pushdown after DROP COLUMN, delete-only commit into dropped table, and 10x Decimal scale corruption in CASE/COALESCE"
status: planned
priority: P0
milestone: MS-0019
depends: []
split-from: ISS-w2e6
created: 2026-12-09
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
