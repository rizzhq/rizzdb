---
id: ISS-4k7w
title: "Correlated subqueries evaluate bound TypedExpr against outer rows instead of AST substitution"
status: done
priority: P1
milestone: MS-0032
depends: [ISS-d931, ISS-k0cf, ISS-h7w8]
created: 2026-12-14
adrs: [ADR-0074]
closed: 2026-12-14
---

# ISS-4k7w — Correlated subqueries evaluate bound TypedExpr against outer rows instead of AST substitution

## Goal

`subquery/correlated.rs` (3,230 LOC) evaluates correlated subqueries by substituting outer
values into the `SqlExpr` AST per outer row, with its own string-level walkers and a
`VirtualReader`, and re-infers types (`infer_corr_default_dt` against `EmptyCatalog`). It is a
third execution path with its own scoping, typing, budgeting, and cancellation.

When this issue closes, correlated subqueries are bound once (outer references as depth > 0
bindings from `ISS-1mda`) and evaluated as `TypedExpr` / bound plans parameterized by outer rows;
the cases a general decorrelation can handle are unnested into joins (cf.
`refs/duckdb/src/planner/subquery/flatten_dependent_join.cpp`,
`refs/datafusion/datafusion/optimizer/src/decorrelate.rs`), the rest run a parameterized subplan
per distinct outer key under `ExecCtx`. AST substitution and the string walkers are deleted, and
`correlated.rs` shrinks by at least half.

The interpreter's own scope code goes with it. The name-list walkers of `correlated.rs`
(`table_ref_column_names`, `inner_scope_tables_with_ctes`, `join_on_scope_with_ctes`,
`col_is_outer`) classify inner and outer references outside `BindScope`. ISS-1mda left them
because this rewrite deletes them. When this issue closes, outer references come from the
binder's depth > 0 bindings, and no scope rule remains in `correlated.rs`.

`correlated.rs` no longer calls the `SqlExpr` interpreter; ISS-73m5 deletes the interpreter
once its other callers have moved.

## Outcome

Correlated statements run from their one bound statement (ADR-0074).

- **Deleted:** `subquery/correlated.rs` (3,230 lines): AST substitution per outer row, its
  string-level scope walkers (`table_ref_column_names`, `inner_scope_tables_with_ctes`,
  `join_on_scope_with_ctes`, `col_is_outer`), its outer-aggregate checks and its type
  re-inference. Also deleted: `infer_expr_static_dt` / `infer_expr_type_with`, which only it used.
- **New:** `subquery/bound_exec.rs` (about 1,100 lines), an executor over `BoundSelect`.
  - Outer references are the binder's `depth > 0` bindings; a subquery runs once per distinct
    value of the outer columns it reads (memo keyed by the `WITH` registration it ran under).
  - A single base-table input pushes its lowerable conjuncts, with outer values and folded
    arithmetic, into the plain plan, and scans only the columns it reads.
  - `WITH` items, derived tables, table functions and join conditions that read the outer row
    run under it. A join condition over outer columns is joined through `BindScope`'s own
    `push_join` / `close_join`.
  - Budget charged per materialized input and subquery result; cancellation checked per row.
- **Binder (`rizzdb-sql`):** `BoundSelect` carries bound `limit_expr` / `offset_expr`.
  `AggregatePlan` rejects a subquery that reads an ungrouped column of its grouped statement.
- **Tests:** `tests/fast/sql/correlated_bound.rs` covers:
  - an uncorrelated subquery over a correlated `WITH` item;
  - `LIMIT` and table-function arguments that read the outer row;
  - join conditions that read the outer row, including `NATURAL` and `LEFT SEMI`;
  - the grouped-column rule.

  Full suite 1,590/1,590, pre-push 8/8, differentials passed.
- **Results:** identical to the pre-change build on all 41 bench queries (25 bench-plan, 4
  correlated, 12 FTS/JSON).
- **Performance** vs the pre-change build (median wall ms, same host):

  | Query | Before | After |
  |---|---:|---:|
  | `corr_scalar_pk` (`j.id = i.id + 1`) | 1,458.8 | 0.95 |
  | `corr_exists_or` (`OR EXISTS`, key + 7) | 728.4 | 1.58 |
  | `corr_case` (subquery in `CASE` branch) | 10.2 | 1.57 |

  Callgrind (median of 3):

  | Query | Δ instructions |
  |---|---:|
  | `corr_case` | −88.2% |
  | `corr_scalar_agg` (decorrelated) | −0.6% |
  | `scalar_subq` | −0.5% |
  | `cte_union` | +0.1% |
  | `union_distinct_cat` | +0.0% |
  | `union_null_arm` | −0.1% |

  `lit_scalar` takes the identical path (total instructions +0.02%).
- **Production LOC:** `rizzdb-query` 40,548 + `rizzdb-sql` 9,076 = 49,624 (milestone baseline
  54,169).

