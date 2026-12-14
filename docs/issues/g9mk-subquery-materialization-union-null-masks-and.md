---
id: ISS-g9mk
title: "Subquery materialization, UNION null masks, and branch unification consume TypedExpr without lowering back to SqlExpr"
status: done
priority: P1
milestone: MS-0032
depends: [ISS-1mda]
created: 2026-12-14
closed: 2026-12-14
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

## Behavior

- A `UNION` result's column types are the bound plan's: the binder unifies the branches
  (an untyped `NULL` arm takes its peers' type) and rejects typed arms with no common type
  (`UNION types Int64 and Text cannot be matched`), for execution and `DESCRIBE` alike.
- A single-column table function's column is named by the item (its alias):
  `generate_series(1, 3) s` yields column `s` in the binder as in execution and PostgreSQL.
- A materialized scalar subquery that yields no row or `NULL` keeps its static type
  (`CAST(NULL AS t)`).

## Tests

- `rizzdb-query` `sql::scope_table::every_scoping_rule_is_described_as_it_executes`: `UNION`
  with an untyped `NULL` in a later branch and after `*`, and an aliased `generate_series`.
- Existing `UNION` type tests (`sql::expressions_cte`, `sql::fts` audit regressions) and the
  psql introspection test (`\d` runs a `UNION` over `generate_series(...) s`).

## Outcome

- `subquery/mod.rs` lost its own `UNION` typing: `expanded_untyped_null_mask`, the per-branch
  type fold, and the name/scope walkers it needed (`build_scope_cols`,
  `select_output_col_names`, `resolve_table_ref_col_names`, the last `// scope:` marker there):
  about 220 lines.
- Scope moved to ISS-gkw3: removing `unify_float_branch_exprs` /
  `coerce_select_branches_in_meta` (the `SqlExpr -> TypedExpr -> SqlExpr` lowering) needs the
  row evaluator to consume `TypedExpr`, which is ISS-gkw3's change; doing it first in
  `expr_eval` would build the evaluator twice. The lowering's only consumer is that evaluator.
- Same-host A/B (`rizzdb-sqlbench`, 50k-row `items`, five `UNION` / scalar-subquery queries,
  5 alternating runs, medians): binding every `UNION` again cost +4% to +9% on sub-millisecond
  queries, so the executor binds only when the branches returned different types or one has a
  bare `NULL` item (otherwise the unification is the identity). After that the change is within
  noise against its parent (-2% to +5%). The milestone's earlier issues together leave short
  queries 5% to 25% slower than the baseline (tens of microseconds); ISS-gkw3 tracks recovering
  that before the milestone's performance gate.
