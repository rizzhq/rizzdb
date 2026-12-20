---
id: ISS-hxbe
title: "VIEW definitions, set operations (UNION/INTERSECT/EXCEPT), and WITH RECURSIVE"
status: done
priority: P2
milestone: MS-0023
depends: []
created: 2026-12-11
adrs: [ADR-0093]
closed: 2026-12-20
---

# ISS-hxbe — VIEW definitions, set operations (UNION/INTERSECT/EXCEPT), and WITH RECURSIVE

## Goal

Support persisted SQL views (`CREATE [OR REPLACE] VIEW`, `DROP VIEW`), set operations
(`UNION [ALL]`, `INTERSECT [ALL]`, `EXCEPT [ALL]`), and recursive CTEs (`WITH RECURSIVE`) across
embedded SQL and `rizzdb-server`, closing common query-shape gaps for reporting and application
queries.

## Outcome

- Implemented `INTERSECT [ALL]`, `EXCEPT [ALL]`, mixed chains with SQL/PostgreSQL `INTERSECT`-tighter
  precedence, and parenthesized branch `ORDER BY`/`LIMIT`/`OFFSET` in `rizzdb-sql` and `rizzdb-exec`
  (`SqlSetKey` multiset evaluation metered through `MemoryManager` with cooperative cancellation).
- Implemented `WITH RECURSIVE` semi-naive fixpoint execution (`UNION` deduplication and `UNION ALL`
  accumulation, `VALUES` anchors, `[NOT] MATERIALIZED` hints, `MemoryManager` metering, and
  cooperative cancellation checks).
- Implemented persisted `CREATE [OR REPLACE] VIEW` and `DROP VIEW [IF EXISTS] [CASCADE | RESTRICT]`
  across `rizzdb-core`, `rizzdb-log` (`CATALOG_KIND_VERSION_9` tags 14/15), `rizzdb-txn` (MVCC +
  transactional DDL + savepoint rollback + WAL/checkpoint recovery), `rizzdb-sql` (isolated-scope
  binder expansion with cycle/depth guards), and `rizzdb-query` (`pg_class`, `pg_attribute`,
  `pg_views`, `information_schema.tables`, `information_schema.views`, `information_schema.columns`).
- Documented the design in `ADR-0093`.
- Verified live against PostgreSQL 19.0 (`pg_regress`: `union.sql` 138/0, `with.sql` 100/0,
  `views.sql` 70/0, `tpch_tiny.sql` 100/0 including TPC-H Q15) and SQLAlchemy (`verify-orm-compat.py`:
  287/0 in `sqlalchemy-upstream` with all 3 previously deselected UNION tests enabled and passing),
  plus unit tests for WAL v9 round-trip/version gating, view WAL/checkpoint recovery, and recursive
  CTE memory-limit & cancellation enforcement.

