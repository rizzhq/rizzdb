---
id: ISS-g9mk
title: "Subquery materialization, UNION null masks, and branch unification consume TypedExpr without lowering back to SqlExpr"
status: planned
priority: P1
milestone: MS-0032
depends: [ISS-1mda]
created: 2026-12-14
---

# ISS-g9mk — Subquery materialization, UNION null masks, and branch unification consume TypedExpr without lowering back to SqlExpr

## Goal

`rizzdb-query` still repairs types on the raw AST after binding: `subquery/mod.rs`
(`expanded_untyped_null_mask`, `materialize_expr`) re-infers `UNION` branch types and replaces
scalar subqueries by untyped literals, and `expr_eval::unify_float_branch_exprs` binds to the IR,
coerces, and then lowers the result back to `SqlExpr`. Each round-trip drops type information
(the `COALESCE`/`CASE` scalar-subquery case in `ISS-4dv9`).

When this issue closes, type coercion runs once over the bound plan (cf.
`refs/datafusion/datafusion/optimizer/src/analyzer/type_coercion.rs`) and the consumers above
take `TypedExpr`/bound plans directly; no `SqlExpr -> TypedExpr -> SqlExpr` lowering remains in
the query path, and materialized subquery results keep their static type (typed `NULL`s).
