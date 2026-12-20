---
id: ISS-33jz
title: "Plain EXPLAIN rejects scalar-function WHERE and expression GROUP BY that execute"
status: done
priority: P2
milestone: MS-0034
depends: []
created: 2026-12-15
closed: 2026-12-20
---

# ISS-33jz — Plain EXPLAIN rejects scalar-function WHERE and expression GROUP BY that execute

## Goal

`EXPLAIN` (without `ANALYZE`) fails on statements that run and that `EXPLAIN ANALYZE` plans,
so a plan choice on those shapes cannot be checked without executing the statement. Found by
the `items` suite of `scripts/bench-smoke.py` (`rizzdb-sqlbench`, 50k rows, JSON bitmap on
`attrs`):

- `EXPLAIN SELECT count(*) FROM items WHERE attrs->>'color' = 'red'` and
  `EXPLAIN SELECT count(*) FROM items WHERE lower(title) = 'x'`: `invalid query: arithmetic,
  CASE, scalar functions, CAST, and subqueries are not supported in this clause`;
- `EXPLAIN SELECT attrs->>'brand' AS b, count(*) FROM items GROUP BY attrs->>'brand'`:
  `invalid query: expression GROUP BY must run via expression evaluator`.

The same `SELECT`s execute, and `EXPLAIN ANALYZE` of the first prints `JsonBitmapScan
idx_items_attrs`. When this closes, `EXPLAIN` of any statement that executes prints the plan
it would run (the same first lines `EXPLAIN ANALYZE` prints), and the suite's `explain_*`
queries can use plain `EXPLAIN`.

## Outcome

Verified that plain `EXPLAIN` already plans scalar-function `WHERE`, JSON path `WHERE` (including
`JsonBitmapScan`), and expression `GROUP BY` identically to `EXPLAIN ANALYZE` on `rizzdb-exec`
(`MS-0038`).

- Switched `explain_json_attr_filter` in `crates/rizzdb-bench/suites/items/read.json` from
  `EXPLAIN ANALYZE` to plain `EXPLAIN`.
- Added regression test `plain_explain_handles_scalar_where_json_bitmap_and_expr_group_by` in
  `crates/rizzdb-query/tests/fast/sql/ddl_dml.rs` asserting exact prefix parity between plain
  `EXPLAIN` and `EXPLAIN ANALYZE` on all three query shapes plus `JsonBitmapScan idx_items_attrs`.
- Gate: `scripts/check-closeout.py --pre-push`.
