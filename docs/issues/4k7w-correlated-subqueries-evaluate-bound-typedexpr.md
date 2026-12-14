---
id: ISS-4k7w
title: "Correlated subqueries evaluate bound TypedExpr against outer rows instead of AST substitution"
status: planned
priority: P1
milestone: MS-0032
depends: [ISS-d931, ISS-k0cf, ISS-h7w8]
created: 2026-12-14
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

The `SqlExpr` interpreter (`eval_sql_expr` / `eval_sql_expr_with`) goes too. Its last callers
besides `correlated.rs` are the `expr_eval/scan.rs` row loop and the FTS top-k tie-break keys in
`fts_pushdown.rs`; they move to bound `TypedExpr`s, and the interpreter is deleted.

