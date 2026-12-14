---
id: ISS-4dv9
title: "Enforce MAX_JOINS, RETURNING MAX_COLUMNS, NATURAL JOIN shadowing, and scalar subquery type preservation"
status: planned
priority: P0
milestone: MS-0032
depends: []
created: 2026-12-14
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
