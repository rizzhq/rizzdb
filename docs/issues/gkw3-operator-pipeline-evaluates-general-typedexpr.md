---
id: ISS-gkw3
title: "Operator pipeline evaluates general TypedExpr and retires the row-at-a-time expr_eval fallback interpreter"
status: in-progress
priority: P1
milestone: MS-0032
depends: [ISS-g9mk]
created: 2026-12-14
adrs: [ADR-0069]
---

# ISS-gkw3 — Operator pipeline evaluates general TypedExpr and retires the row-at-a-time expr_eval fallback interpreter

## Scope after the split

The single pipeline is three issues: this one (typed operators over a single-table scan),
ISS-d931 (joins in the operator tree) and ISS-k0cf (FTS and JSON pushdown as scans). This
issue closes when `Filter` / `Project` / `Aggregate` / `Sort` / `Distinct` / `Limit` operators
evaluate coerced `TypedExpr` over batches (vector kernels from `vec_expr.rs`, a per-row
`eval_typed_expr` fallback inside the operator), every single-table expression `SELECT` (with
`GROUP BY` / `HAVING` / `ORDER BY` expressions) plans into them from the bound plan, and the
`SqlExpr` evaluator (`eval_sql_expr_with`) and the branch-unification lowering have no caller
left on that path. Deleting `expr_eval/scan.rs` and `agg.rs` entirely finishes with ISS-d931
and ISS-k0cf, which take their join and pushdown parts.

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

## Plan and progress

Done (commits `e25eee6`, `3721686`):
- `vec_expr::CompiledExpr::Row` evaluates a bound `TypedExpr` no vector kernel covers row by
  row inside the batch (`eval_typed_expr`), typing the column from its values as the row path
  did; a result with such a column is reconciled once complete.
- The vector scan runs `ORDER BY` (the binder classifies each key as an output column or an
  input expression), `DISTINCT`, `OFFSET`, `LIMIT` and `t.*`. Instrumented over the fast suites,
  the single-table row loop in `exec_scan_with_exprs` is reached only by joins (ISS-d931) and
  by statements the binder rejects.

Next:
1. Aggregates: one typed aggregate executor for every expression aggregate. Group keys and
   aggregate arguments bind once against the scan's schema and evaluate per batch
   (`compile_typed_expr`, vector or `Row`), folding into the existing accumulators
   (`ExprAggState`: `STRING_AGG`, `DISTINCT`, `SUM` widening on overflow); post-aggregate
   items, `HAVING` and `ORDER BY` bind against the `[groups..., aggregates...]` output and run
   as compiled expressions. The grouping rules (alias expansion, ungrouped-column errors)
   move into `rizzdb-sql`. Instrumented, the remaining row-loop reasons were `STRING_AGG`,
   `SUM` overflow widening, `MIN` over `Json`, and an outer join.
2. Errors the binder raises replace the row loop's for single-table statements; then
   `exec_scan_with_exprs` / `exec_agg_from_rows` keep only the join input (ISS-d931).
3. `unify_float_branch_exprs` / `coerce_select_branches_in_meta` lose their consumer and go.
4. Same-host A/B, including the short-query regression listed above.

