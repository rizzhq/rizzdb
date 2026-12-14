---
id: ISS-d931
title: "Joins plan into the operator tree over TypedExpr instead of execute_logical and the expression join loop"
status: in-progress
priority: P1
milestone: MS-0032
depends: [ISS-gkw3]
split-from: ISS-gkw3
created: 2026-12-14
---

# ISS-d931 — Joins plan into the operator tree over TypedExpr instead of execute_logical and the expression join loop

## Goal

Joins run outside the operator pipeline: `execute_logical` evaluates `LogicalPlan::Join`
trees, and `expr_eval/scan.rs::exec_joins_with_expr_on` joins rows for outer joins whose `ON`
is not a column equality, each with its own scoping, budgeting and cancellation. After ISS-gkw3
the typed operators sit only above a single-table scan.

When this issue closes, every join (inner, `LEFT`, `NATURAL`, `LEFT SEMI` / `LEFT ANTI`, with an
equality key and any residual `TypedExpr` `ON`) is a physical operator in the same tree as the
scans and the typed operators (cf. `refs/duckdb/src/execution/physical_plan_generator.cpp`),
built from the bound plan's joins and `BindScope` slots; `execute_logical` and
`exec_joins_with_expr_on` are deleted, and the join operators poll `ExecCtx` and charge the query
pool per batch.

## Plan and progress

Join execution today:
- `execute_logical` (`join.rs`, with `join/stream.rs` and `join/lookup.rs`) evaluates the
  logical binder's `LogicalPlan::Join` trees. That binder (`binder.rs`) has its own `BoundExpr`
  language, so an `ON` it cannot express makes the SQL layer route the statement elsewhere.
- `exec_joins_with_expr_on` joins full row sets in a nested loop for outer joins whose `ON` is
  not a column equality. The aggregate row loop sits on top of it.

A `TypedExpr` residual on `LogicalPlan::Join` would have to survive every rewrite in
`rewrite.rs` that moves or prunes columns, so the joins move off `LogicalPlan` instead.

Steps:
1. A join tree built from the bound plan (`BoundSelect` joins and `BindScope` slots):
   - Leaves are single-table physical scans with their own pushed conjuncts.
   - Each join step has equality keys (left slot, right slot of comparable types) and a
     residual coerced `TypedExpr` over the combined slots.
   - Execution is left-deep: build sides are materialized and charged to the query pool, and
     the probe side streams batch by batch, polling cancellation per batch.
   - Output columns are the input scope's slots, with `SEMI` / `ANTI` right sides dropped as
     `close_join` does.
   - The expression scan and `vec_agg` consume this stream as their input. This replaces
     `exec_joins_with_expr_on` and the join loop in `expr_eval/scan.rs`.
2. Plain join statements run on the same tree. Port the access-path work of `execute_logical`
   onto its steps:
   - key lookups of a small build side;
   - `LIMIT` over primary-key lookups;
   - the larger side as the probe;
   - the `Int64` columnar hash.

   Measure with `eshop-analytics` and the join benches against the parent. Then delete
   `execute_logical` and the `LogicalPlan::Join` evaluation.
