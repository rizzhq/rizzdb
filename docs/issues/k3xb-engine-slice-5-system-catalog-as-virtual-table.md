---
id: ISS-k3xb
title: "Engine slice 5: system catalog as virtual table scans"
status: done
priority: P2
milestone: MS-0038
depends: [ISS-d0dh]
created: 2026-12-15
adrs: [ADR-0079]
closed: 2026-12-16
---

# ISS-k3xb — Engine slice 5: system catalog as virtual table scans

## Goal

`pg_catalog` and `information_schema` as scan sources of the new engine instead of an AST rewrite with its own materialization. Gate as slice 1, plus the driver and ORM suites.

## Outcome

`pg_catalog` and `information_schema` views are scan sources of the new engine: `rizzdb-query`
wraps the transaction in a `CatalogStorage` that materializes a view's rows from the statement's
catalog snapshot and forwards every other table. Catalog functions (`pg_get_constraintdef`,
`pg_get_indexdef`, `to_regclass`, `::regclass`) are a `QueryCtx` capability built over an
explicit snapshot instead of thread-local state; a plan reports `calls_catalog()` and only such
plans build the snapshot. Object-identifier columns (`CatalogLookup::oid_column`) compare with
quoted integers; other columns keep strict typing. ADR-0079 amended.

- MET — views as scan sources, no AST rewrite on the new engine's path: catalog joins, filters,
  aggregates and subqueries run on ordinary nodes. Uncovered `SELECT` shapes in the workspace
  differential fell from 154 to 102; the 6 catalog-related ones left are correlated `ARRAY`
  subqueries under `CASE` or in `UNION` arms (ISS-91rr).
- MET — differential: workspace 1656/1656 with the comparison on; release differentials
  356/356 (15944 compared); pre-push 12/12 (18897 compared); CI green for 0819a69.
- MET — driver and ORM suites against a server built with `engine-diff`: ORM suite
  `--require-all` 322 passed, 51 skipped, 0 failed (SQLAlchemy upstream and ORM, Drizzle, sqlx,
  psql, psycopg); `test-pg-drivers.py` psycopg, tokio-postgres, sqlx pass.
- NOT RUN — `verify-pg-compat.py --engine-diff`: no PostgreSQL server binaries on the cloud
  devbox.
- Bench engine-ab-9 (gate as slice 1): every read the new engine runs is within 10% or faster
  (`sql_pk_point` −50%, `sql_pk_in_50` −38.7%, `3b` −13.2%, `pure_bitmap_facets` −0.9%). The
  flagged rows are the known open ones: `oltp/2d` +30.3% (ISS-f7e6) and the DML rows
  `dml_delete_range_100` +29.5%, `dml_update_range_100` +14.2%, `fts_update_docs` +60.9%
  (ISS-dhc0). This issue adds no regression.
