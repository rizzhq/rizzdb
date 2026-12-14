---
id: ISS-gkw3
title: "Operator pipeline evaluates general TypedExpr and retires the row-at-a-time expr_eval fallback interpreter"
status: in-progress
priority: P1
milestone: MS-0032
depends: [ISS-g9mk]
created: 2026-12-14
---

# ISS-gkw3 — Operator pipeline evaluates general TypedExpr and retires the row-at-a-time expr_eval fallback interpreter

## Goal

A SQL query can still run through two executors: the vectorized `Operator` pipeline (`exec.rs`,
with `ExecCtx` and `EnsureCooperative`) and a row-at-a-time fallback interpreter in
`expr_eval/scan.rs` + `expr_eval/agg.rs` (~3,400 LOC) outside that pipeline. Joins, aggregates,
and expression semantics exist twice and drift (`NATURAL JOIN`, `COALESCE` with correlated
scalar subqueries), and `MS-0023` (`RIGHT`/`FULL JOIN`, views, `WITH RECURSIVE`, window
functions) would have to be built twice.

When this issue closes, the `Operator` pipeline evaluates general `TypedExpr` (via `vec_expr.rs`
/ `eval_typed_expr`, with a per-row fallback inside an operator where no vector kernel exists),
every SQL `SELECT` plans into one physical plan (cf.
`refs/duckdb/src/execution/physical_plan_generator.cpp`), and `expr_eval/scan.rs` and
`expr_eval/agg.rs` are deleted. Same-host benchmarks stay within the milestone's noise bound.

The branch-unification lowering goes with it (moved from ISS-g9mk): once the evaluator
consumes coerced `TypedExpr`, `expr_eval::unify_float_branch_exprs`,
`rizzdb_sql::coerce_select_branches_in_meta` and `lower_coerced_preserving_colrefs` have no
consumer and are deleted, so no `SqlExpr -> TypedExpr -> SqlExpr` lowering remains in the query
path.

Performance to recover here: at `ee0fcc3` short queries (`rizzdb-sqlbench`, 50k rows:
`UNION` over small PK ranges, a CTE `UNION`, a scalar subquery, `SELECT id, 5 ... WHERE id < 50`)
run 5% to 25% slower than at the baseline `046e439` (tens of microseconds, accumulated over
ISS-4gts, ISS-1mda and ISS-vjtv). The milestone's performance gate needs them back within noise.

