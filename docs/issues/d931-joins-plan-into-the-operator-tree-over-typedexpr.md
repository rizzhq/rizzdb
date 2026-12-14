---
id: ISS-d931
title: "Joins plan into the operator tree over TypedExpr instead of execute_logical and the expression join loop"
status: planned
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
