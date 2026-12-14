---
id: ISS-gkw3
title: "Operator pipeline evaluates general TypedExpr and retires the row-at-a-time expr_eval fallback interpreter"
status: done
priority: P1
milestone: MS-0032
depends: [ISS-g9mk]
created: 2026-12-14
adrs: [ADR-0069]
closed: 2026-12-14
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

## Outcome

- **Expressions in the vector scan.** A bound `TypedExpr` that no vector kernel covers runs per
  row inside the batch (`CompiledExpr::Row`). The vector scan also runs `ORDER BY`,
  `DISTINCT`, `OFFSET`, `LIMIT` and `t.*`.
- **One aggregate plan (ADR-0069).**
  - The binder resolves output aliases in `GROUP BY` and `HAVING`.
  - `rizzdb_sql::AggregatePlan` splits a bound grouped `SELECT` into keys and aggregate calls
    over the input, and items, `HAVING` and `ORDER BY` over the aggregate row. It rejects
    ungrouped columns.
  - One executor (`sql/vec_agg.rs`) runs every plan:
    - column-only keys and arguments use the planner's own aggregation;
    - otherwise the columnar `Aggregator` folds compiled batch columns;
    - `STRING_AGG`, and `SUM` past `Int64`, use the general accumulators.
  - Deleted:
    - the `SqlExpr`-matching vectorized aggregate (`try_exec_agg_vectorized`,
      `build_direct_agg_projection`);
    - the plain-aggregate shortcut;
    - their post-aggregate `SqlExpr` evaluation.
- **No lowering.** `unify_float_branch_exprs` and `coerce_select_branches_in_meta` (with the
  `TypedExpr` → `SqlExpr` lowering) are deleted. Statements without `FROM` and the joined-row
  `ON` test evaluate bound, coerced expressions.
- **Binder errors.**
  - `WHERE`, `HAVING` and `JOIN ON` must be boolean at bind time, also on an empty table.
  - A single-table statement the vector scan cannot compile fails with the binder's error.
  - Instrumented over the fast suites, the single-table scan and aggregate row loops are now
    reached by no statement. Only joins (ISS-d931) and catalog relations reach them.
- **Still on the `SqlExpr` interpreter** (filed as ISS-m34t, or already planned):
  - joins with conditions the scan cannot split (ISS-d931);
  - FTS / JSON aggregate and scan pushdown (ISS-k0cf);
  - DML and constant expressions (ISS-m34t);
  - correlated subqueries (ISS-4k7w).
- **Same-host A/B** (row storage, 50k rows, 5 alternating runs, medians in ms; same rows on
  every query):

  | Query | 046e439 (baseline) | 0ef4dbc (before) | this issue |
  |---|---|---|---|
  | `GROUP BY cat % 5` with `SUM(price * 2)` | 25.80 | 25.38 | 18.12 |
  | `STRING_AGG` over 2k rows | 0.915 | 0.931 | 0.843 |
  | `GROUP BY cat`, plain | 2.335 | 2.358 | 1.895 |
  | `HAVING` + `ORDER BY` | 2.501 | 2.433 | 2.425 |
  | `COUNT(*) + 1 ... WHERE id < 50` | 0.014 | 0.016 | 0.019 |
  | `UNION` with a `NULL` arm | 0.107 | 0.151 | 0.140 |
  | `CTE` + `UNION` | 0.239 | 0.313 | 0.291 |
  | PK `IN (50 keys)` | 0.541 | 0.611 | 0.649 |
  | PK point | 0.086 | 0.095 | 0.095 |

  - Against its parent, this issue is faster or within noise everywhere except the short
    expression aggregate: +3 µs for the bind of the aggregate plan.
  - Against the milestone baseline, short statements still carry the binding cost added by
    ISS-4gts, ISS-1mda and ISS-vjtv: +10–36% on statements of tens of µs. Recovering it, for
    example by binding once per statement and reusing the plan, is required before the
    milestone performance gate.
- **Verification:**
  - `scripts/check-closeout.py --pre-push`: 8/8.
  - `--differentials`: passed.
  - Fast suites: 300/300 after every step.
