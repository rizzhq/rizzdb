---
id: MS-0023
title: "Advanced SQL: views, set operations, subqueries, and window functions"
status: active
created: 2026-12-11
---

# MS-0023 — Advanced SQL: views, set operations, subqueries, and window functions

## Goal

Deliver the advanced analytical and relational SQL features split out of `MS-0020` so reporting,
BI, and complex application queries run natively on RizzDB with differential verification against
PostgreSQL and SQLite:

- `RIGHT` and `FULL` outer joins and correlated scalar/`EXISTS` subqueries (`ISS-xwph`);
- Persisted `VIEW` definitions, set operations (`UNION` / `INTERSECT` / `EXCEPT`), and
  `WITH RECURSIVE` CTEs (`ISS-hxbe`);
- SQL window functions (`OVER`, `PARTITION BY`, `ORDER BY`, row/range frames) (`ISS-tqcm`);
- `array_agg(... ORDER BY ...)` and `unnest` / `generate_subscripts` SRFs for full ORM reflection
  (`ISS-bkqg`);
- PostgreSQL sequences (`SERIAL` / `BIGSERIAL` / `IDENTITY`), `UUID`, `TIMESTAMPTZ`,
  `COPY TO STDOUT`, and `CREATE SCHEMA` (`ISS-6bgk`).

## Exit criteria

Agreed with the user at activation:

1. **Outer joins and correlated subqueries (`ISS-xwph`):** `RIGHT [OUTER] JOIN` and
   `FULL [OUTER] JOIN` (including memory-bounded spill under `query_memory_limit`) and correlated
   scalar / `EXISTS` / `NOT EXISTS` subqueries in `SELECT`, `WHERE`, and `HAVING` execute across
   `row` and `column` storage and match live PostgreSQL 19.0 across NULL keys, empty sides, and
   multi-row matches (unblocking the skipped correlated TPC-H queries in `tests/pg_regress/tpch_tiny.sql`).
2. **Persisted views, set operations, and `WITH RECURSIVE` (`ISS-hxbe`):** `CREATE [OR REPLACE] VIEW`
   and `DROP VIEW` (persisted via WAL/manifest and exposed in `pg_catalog` /
   `information_schema.views`), `INTERSECT [ALL]` and `EXCEPT [ALL]` (plus parenthesized branch
   `ORDER BY`/`LIMIT`/`OFFSET` across `UNION`/`INTERSECT`/`EXCEPT`), and full `WITH RECURSIVE`
   match live PostgreSQL 19.0 (unblocking TPC-H Q15 and the 3 skipped SQLAlchemy union tests).
3. **Window functions (`ISS-tqcm`):** `OVER ([PARTITION BY ...] [ORDER BY ...] [ROWS|RANGE ...])`,
   named `WINDOW` clauses, `ROW_NUMBER`, `RANK`, `DENSE_RANK`, `LAG`, `LEAD`, `FIRST_VALUE` /
   `LAST_VALUE` / `NTH_VALUE`, and windowed `SUM`/`COUNT`/`AVG`/`MIN`/`MAX` (plus aggregate
   `FILTER (WHERE ...)`) respect `query_memory_limit` and `statement_timeout`, and upstream
   SQLAlchemy `WindowFunctionTest` passes.
4. **Native SQL `ARRAY`, ordered-set `array_agg` / `string_agg`, and SRFs (`ISS-bkqg`, closes
   `DIFF-08`):** native SQL `ARRAY` values/columns and `pgwire` array codec, `array_agg(... ORDER BY ...)`
   and `string_agg(... ORDER BY ...)`, `unnest(...)` / `generate_subscripts(...)` SRFs (with
   `LATERAL` SRF join support as needed for catalog reflection), and `VALUES (...)` as a standalone
   `FROM` source; all 3 previously skipped SQLAlchemy reflection methods (`get_pk_constraint`,
   `get_unique_constraints`, `get_indexes`) pass unskipped (`sqlalchemy-orm`: 12 passed, 0 skipped,
   0 failed).
5. **Sequences, `UUID`, `TIMESTAMPTZ`, `COPY TO STDOUT`, and `CREATE SCHEMA` (`ISS-6bgk`):**
   persistent `SEQUENCE` objects (`CREATE`/`ALTER`/`DROP SEQUENCE`, `nextval`/`currval`/`setval`,
   `SERIAL`/`BIGSERIAL`/`SMALLSERIAL`/`GENERATED ... AS IDENTITY`, `TRUNCATE ... RESTART/CONTINUE IDENTITY`),
   native `UUID` (OID 2950) and `TIMESTAMPTZ` (OID 1184) types with text/binary `pgwire` codecs,
   `COPY ... TO STDOUT` (text and CSV), and `CREATE SCHEMA`/`DROP SCHEMA` + `search_path`
   resolution; upstream SQLAlchemy `UuidTest`, `DateTimeTZTest`, and `HasSequenceTest` pass.
6. **ADRs, documentation, and 100% green hosted CI:** lasting format/contract/execution decisions
   are recorded in accepted/amended `ADR-NNNN` records, `docs/postgresql-compatibility.md` is updated
   (closing `DIFF-08` and refreshing PCI), and hosted `nightly.yml` (including `pg-compat`,
   `orm-compat`, `differentials`, and `sanitizers`) is 100% green on the closing commit.

## Protocol

- **Differential oracle:** Every new SQL feature is verified against live PostgreSQL 19.0
  (`scripts/verify-pg-compat.py --expect-pg-major 19`) in both `row` and `column` layouts via
  `tests/pg_regress/*.sql`, alongside focused Rust unit/integration tests across `rizzdb-sql`,
  `rizzdb-exec`, `rizzdb-query`, `rizzdb-txn`, and `rizzdb-server`.
- **Skip removal:** Whenever an issue lands a capability that resolves an existing
  `@skip[planned:...]` tag in `tests/pg_regress/*.sql` or a deselected test/suite in
  `scripts/verify-orm-compat.py`, that skip is removed and verified green in the same issue.
- **Resource bounds:** Every new blocking or buffering operator (`FULL JOIN`, `INTERSECT`/`EXCEPT`,
  `WINDOW`, ordered `array_agg`/`string_agg`, `WITH RECURSIVE` working tables) charges memory
  through `MemoryManager` / `QueryCtx` and checks `statement_timeout` / cancellation cooperatively.

## Scope

In scope: the 5 planned `MS-0023` issues (`ISS-xwph`, `ISS-hxbe`, `ISS-tqcm`, `ISS-bkqg`,
`ISS-6bgk`), including closing `DIFF-08` (native `ARRAY`), aggregate `FILTER (WHERE ...)`,
`LATERAL` SRF joins needed for reflection, standalone `FROM (VALUES ...)`, and
`TRUNCATE ... RESTART/CONTINUE IDENTITY`.

Out of scope: partitioned tables (`ISS-0020`), parallel morsel execution (`MS-0010`), data-modifying
CTEs (`WITH d AS (INSERT ... RETURNING *)`), user-defined PL/pgSQL functions, and HA/replication
(`MS-0025`).
