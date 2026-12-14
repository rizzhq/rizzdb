---
id: ISS-1mda
title: "Single SqlBinder namespace for FROM, JOIN ON, NATURAL, SEMI/ANTI, CTE, derived tables, and wildcards"
status: planned
priority: P1
milestone: MS-0032
depends: []
created: 2026-12-14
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
