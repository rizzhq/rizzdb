---
id: ISS-4dv9
title: "Enforce MAX_JOINS, RETURNING MAX_COLUMNS, NATURAL JOIN shadowing, and scalar subquery type preservation"
status: done
priority: P0
milestone: MS-0032
depends: []
created: 2026-12-14
closed: 2026-12-14
---

# ISS-4dv9 — Enforce MAX_JOINS, RETURNING MAX_COLUMNS, NATURAL JOIN shadowing, and scalar subquery type preservation

## Goal

Address four SQL parser/describe/subquery P0 defects surfaced by the `MS-0029` closing blind audit on `55fd618`:

1. **`MAX_JOINS` cap (`crates/rizzdb-sql/src/parser.rs`)**: Cap the number of `JOIN` clauses per query (e.g., `MAX_JOINS = 64`) and bump `nodes` per `JOIN` so repeated `LEFT SEMI JOIN` / `LEFT ANTI JOIN` chains cannot build 50,000-deep left-deep `LogicalPlan::Join` trees and overflow the stack in `rewrite.rs` / `Drop`.
2. **`describe_returning_items` column cap (`crates/rizzdb-sql/src/describe.rs`)**: Enforce `MAX_COLUMNS` before expanding `Wildcard` / `QualifiedWildcard` in `describe_returning_items` so `DELETE FROM wide RETURNING *, *, ...` fails cleanly instead of allocating millions of unmetered `PreparedDescription` columns.
3. **Scalar subquery static type preservation (`crates/rizzdb-query/src/sql/subquery/mod.rs`, `crates/rizzdb-query/src/sql/subquery/correlated.rs`)**:
   - In `materialize_expr`, emit a typed `CAST(NULL AS <dt>)` when an empty or NULL-returning typed scalar subquery is replaced, preserving `Float64`/`Decimal` branch unification in `COALESCE`/`CASE` and `UNION`.
   - In `infer_corr_default_dt`, resolve correlated `ScalarSubquery` types against `ReaderCatalog(vreader)` instead of `EmptyCatalog` so short-circuited `COALESCE(a.x, (SELECT b.y ...)) / 2` performs floating-point/decimal division matching PostgreSQL.
4. **`NATURAL JOIN` right-hand column shadowing (`crates/rizzdb-sql/src/describe.rs`, `crates/rizzdb-query/src/sql/expr_eval/scan.rs`)**: Keep right-hand common columns with `natural_shadow = true` (skipping them on `*` and unqualified lookups while preserving `b.*` and `b.id`) so `describe.rs` and `expr_eval/scan.rs` match `binder.rs`, `ir.rs`, and PostgreSQL.

## Behavior

- A `FROM` clause joins at most `MAX_JOINS` (64) tables after the first, counting comma, `JOIN`,
  `NATURAL`, `LEFT [OUTER|SEMI|ANTI]` and `CROSS` joins alike; the 65th fails at parse time with
  "query exceeds maximum join count (64) in one FROM clause". Each join also counts one node
  toward the parser's node limit.
- `DESCRIBE` of `… RETURNING` checks the projection width before expanding each item, so
  repeated `*` fails with "RETURNING projection exceeds maximum column limit (1600)" instead of
  allocating the product. Execution already enforced the same limit.
- After `NATURAL JOIN`, the right-hand copies of the common columns stay in scope but are hidden
  from `*` and unqualified names; `r.id`, `r.*` and qualified references in `WHERE`, `GROUP BY`
  and correlated subqueries resolve to them. `DESCRIBE` names and types follow the same rule,
  and expression types in `DESCRIBE` bind against the catalog, so subquery types are known.
- An uncorrelated scalar subquery that returns no row or a NULL is replaced by a NULL cast to the
  subquery's column type, so `COALESCE`/`CASE` keep the static type (`double precision`
  division instead of integer division).

## Tests

`crates/rizzdb-query/tests/fast/sql/scope_limits.rs`:
`a_select_joins_at_most_max_joins_tables`, `returning_wildcards_are_bounded_by_max_columns`,
`natural_join_keeps_qualified_right_columns`,
`an_empty_or_null_scalar_subquery_keeps_its_static_type`. All four failed before the change.

## Outcome

Done. `MAX_JOINS` lives in `parser.rs` next to the other limits for now; `ISS-w8pv` moves all of
them into one `QueryLimits` table, so no ADR is written here. `describe.rs` gained a
`natural_shadow` flag on its scope columns and binds expressions through the new
`ir::bind_expr_in_meta_permissive_in`, which takes a catalog and the shadow mask; this is the
fifth copy of the NATURAL rule that `ISS-1mda` and `ISS-vjtv` delete. `expr_eval/scan.rs` was
not changed: no query through the row interpreter gave a wrong answer for the NATURAL cases
above (projection, aggregates, correlated references all matched PostgreSQL). The correlated
`COALESCE(a.x, (SELECT …)) / 2` case is fixed by the typed NULL in `materialize_expr` together
with existing inference, so `infer_corr_default_dt` was not changed.
