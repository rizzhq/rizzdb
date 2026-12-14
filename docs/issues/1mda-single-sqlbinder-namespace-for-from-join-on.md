---
id: ISS-1mda
title: "Single SqlBinder namespace for FROM, JOIN ON, NATURAL, SEMI/ANTI, CTE, derived tables, and wildcards"
status: done
priority: P1
milestone: MS-0032
depends: []
created: 2026-12-14
adrs: [ADR-0068]
closed: 2026-12-14
---

# ISS-1mda — Single SqlBinder namespace for FROM, JOIN ON, NATURAL, SEMI/ANTI, CTE, derived tables, and wildcards

## Goal

Scope resolution for `FROM`, `NATURAL JOIN` column shadowing, `LEFT SEMI/ANTI JOIN ... ON`
visibility, sibling CTEs, derived tables, `*`/`t.*` expansion, and untyped `NULL`s across
`UNION` branches is implemented independently in six places: `rizzdb-sql` `ir.rs` (`SqlBinder`),
`describe.rs`, `binder.rs`, and in `rizzdb-query` `subquery/correlated.rs`, `subquery/mod.rs`,
and `expr_eval/`. Across the six `MS-0029` audit rounds each new scoping rule was broken in each
copy in turn (~45% of all P0s, including `ISS-4dv9`).

When this issue closes:

- `SqlBinder` owns one incremental namespace (a `ParseNamespaceItem`-style item per `FROM` entry
  with per-column visibility, cf. `refs/postgres/src/backend/parser/parse_relation.c`, and
  DuckDB's bind context in `refs/duckdb/src/planner/binder.cpp` /
  `refs/duckdb/src/planner/binder/query_node/bind_select_node.cpp`) that resolves every column
  reference to an integer binding `(scope, column, depth)` once per query, including outer
  references from correlated subqueries.
- `binder.rs` scope code is deleted or reduced to a thin adapter over the namespace; no other
  module re-implements `NATURAL`, `USING`, `SEMI/ANTI`, CTE, derived-table, or wildcard rules.
- An `xtask` lint or module-visibility rule keeps scope logic from re-appearing outside the
  binder.
- A differential table test (live PostgreSQL + SQLite oracles) covers each scoping rule through
  `SELECT`, `DESCRIBE`/prepared describe, `RETURNING`, scalar/`EXISTS`/`IN` subqueries, and
  `UNION` branches.

## Behavior

- `rizzdb_sql::BindScope` (ADR-0068) is the `FROM` clause's namespace:
  - `push_item` adds an item; `push_join` adds a join's right side (NATURAL common pairs,
    shadowing, ambiguity and type checks); `close_join` applies SEMI/ANTI visibility;
  - `star` / `qualified_star` expand wildcards; `resolve_local` resolves references;
  - `resolve_named` / `resolve_flat` resolve over flat schemas; `TableRef::qualifier` names an
    item.
- Users: the IR binder; the logical binder (`binder.rs`, now a `ColumnId` adapter over the
  namespace); the statement describer (`SELECT`, DML parameter scopes, `RETURNING`); the
  branch-coercion pass; the expression evaluator (`build_scan_schema`, joins with expression
  `ON`, `resolve_col_in_meta`); and the subquery scope builders (`collect_scope_schema`, the
  wildcard name scope).
- Eleven inline qualifier derivations are now `TableRef::qualifier`.
- `NATURAL JOIN` with a common name that appears more than once on the left is an error on
  every path; before, the IR binder, describer and evaluator shadowed it silently.
- `cargo xtask check-disallowed` scope rules: outside `ir.rs`, a join's `.natural` flag may only
  be passed to `push_join` or copied in an AST literal, and `natural_shadow` is not used, unless
  a `// scope: <why>` marker gives the reason (5 marked: decorrelation bail-outs and namespace
  conversions to flat schemas).

## Tests

- `tests/pg_regress/scoping.sql` (live PostgreSQL differential, row and column layouts; 76
  steps): NATURAL (unqualified, qualified, `*`, `t.*`, LEFT), JOIN ON, derived tables with
  column aliases, sibling and shadowing CTEs, correlated scalar/EXISTS/IN subqueries, UNION
  NULL typing, and RETURNING wildcards. Passed locally against PostgreSQL 16.
- `rizzdb-query` `sql::scope_table`:
  - each rule's described columns equal its executed columns (15 queries, SEMI/ANTI included);
  - SEMI/ANTI joins equal their EXISTS forms, and their right side is out of scope after the
    join;
  - an ambiguous NATURAL column is rejected.
- xtask fixture `tests/fixtures/scope/rules.rs` (3 violations; push_join arguments split over
  lines, AST copies, markers, method calls named `natural`, test code pass).

## Outcome

Done, with two scope cuts that later issues of this milestone pick up:

- **The correlated interpreter's name-list walkers remain.** They classify inner and outer
  references by names, without types. Their rules are a subset of `BindScope`'s, and ISS-4k7w
  deletes them with the interpreter (added to its goal).
- **The expression evaluator still drops right `NATURAL` common columns from its flat
  output.** So `r.id` after a `NATURAL JOIN` resolves only on the bound paths. Its pairing now
  comes from `push_join`; the flat output goes with ISS-gkw3.

The differential oracle is live PostgreSQL only. SQLite has no `SEMI` / `ANTI` join syntax
either, so those, and the statement descriptions, are covered by the `scope_table` test. The
scope-rules lint covers `rizzdb-sql`, `rizzdb-query` and `rizzdb-server`.

