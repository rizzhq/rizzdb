---
id: MS-0023
title: "Advanced SQL: views, set operations, subqueries, and window functions"
status: done
created: 2026-12-11
closed: 2026-12-21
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

## Outcome

All 5 planned issues (`ISS-xwph`, `ISS-hxbe`, `ISS-tqcm`, `ISS-bkqg`, `ISS-6bgk`) are closed and
verified on `main` (`f866332`), with 4 accepted ADRs (`ADR-0093`, `ADR-0094`, `ADR-0095`,
`ADR-0096`).

Exit-criterion verdicts:

1. **Outer joins and correlated subqueries (`ISS-xwph`) — MET:** Implemented `RIGHT [OUTER] JOIN`,
   `FULL [OUTER] JOIN`, and `NATURAL RIGHT/FULL JOIN` across in-memory hash joins, spilling Grace
   hash joins, and chunked BNL under `query_memory_limit`, plus correlated scalar and
   `EXISTS`/`NOT EXISTS` subqueries across `SELECT`, `WHERE`, `HAVING`, and `ORDER BY` (combined
   with `GROUP BY`). Live PostgreSQL 19.0 differential suites (`join.sql`, `subselect.sql`, and
   `tpch_tiny.sql` with TPC-H Q2, Q4, Q11, Q17, Q20, Q21, Q22 unblocked) pass 100% across `row`
   and `column` storage.
2. **Persisted views, set operations, and `WITH RECURSIVE` (`ISS-hxbe`, `ADR-0093`) — MET:**
   Implemented WAL/manifest-persisted `CREATE [OR REPLACE] VIEW` and `DROP VIEW` (with
   transactional DDL, savepoint rollback, `pg_views`, and `information_schema.views`),
   `INTERSECT [ALL]` and `EXCEPT [ALL]` with parenthesized branch `ORDER BY`/`LIMIT`/`OFFSET`, and
   semi-naive `WITH RECURSIVE` fixpoint evaluation with batch coalescing and accurate per-batch
   memory reservations (`f866332`). Live PostgreSQL 19.0 suites (`union.sql`, `with.sql`,
   `views.sql`, `tpch_tiny.sql` including Q15) and all 3 previously deselected upstream SQLAlchemy
   union tests pass 100%.
3. **Window functions (`ISS-tqcm`, `ADR-0094`) — MET:** Implemented `OVER`, `PARTITION BY`,
   `ORDER BY`, `ROWS`/`RANGE`/`GROUPS` frames (including binary `interval` frame parameters), named
   `WINDOW` clauses, `ROW_NUMBER`, `RANK`, `DENSE_RANK`, `PERCENT_RANK`, `CUME_DIST`, `NTILE`,
   `LAG`, `LEAD`, `FIRST_VALUE`/`LAST_VALUE`/`NTH_VALUE`, windowed aggregates, and aggregate
   `FILTER (WHERE ...)`, bounded by `query_memory_limit` and `statement_timeout`. Live PG 19.0
   (`window.sql` 52/0, `aggregates.sql` 94/0) and upstream SQLAlchemy `WindowFunctionTest` (5/5)
   pass 100%.
4. **Native SQL `ARRAY`, ordered-set `array_agg` / `string_agg`, and SRFs (`ISS-bkqg`, `ADR-0095`,
   closes `DIFF-08`) — MET:** Implemented native 1D SQL `ARRAY` types/columns with text & v3 binary
   `pgwire` codecs, `array_agg`/`string_agg` `ORDER BY`, `unnest`/`generate_subscripts`/
   `generate_series` SRFs (including `LATERAL` SRF joins and `WITH ORDINALITY`), and standalone
   `FROM (VALUES ...)`. Closed `DIFF-08`; all 3 previously skipped SQLAlchemy reflection methods
   (`get_pk_constraint`, `get_unique_constraints`, `get_indexes`) pass unskipped (`sqlalchemy-orm`:
   12 passed, 0 skipped, 0 failed), alongside `ArrayTest`, `HasIndexTest`, and
   `CompositeKeyReflectionTest` and live PG 19.0 `arrays.sql` (48/0).
5. **Sequences, `UUID`, `TIMESTAMPTZ`, `COPY TO STDOUT`, and `CREATE SCHEMA` (`ISS-6bgk`,
   `ADR-0096`) — MET:** Implemented WAL v10 persistent `SEQUENCE` objects (`CREATE`/`ALTER`/`DROP`,
   non-transactional durable `nextval`/`setval`, per-session `currval`/`lastval` `55000`,
   `SERIAL`/`BIGSERIAL`/`SMALLSERIAL`, `GENERATED {ALWAYS | BY DEFAULT} AS IDENTITY` with `428C9`
   and `OVERRIDING`, `INSERT ... DEFAULT VALUES`, `TRUNCATE ... RESTART/CONTINUE IDENTITY`,
   `COPY FROM STDIN` volatile defaults), native `UUID` (OID `2950`/`2951`, `gen_random_uuid()`) and
   `TIMESTAMPTZ` (OID `1184`/`1185`) with text/binary `pgwire` codecs, streaming `COPY ... TO STDOUT`
   (text/CSV, table/query), and persistent `CREATE`/`DROP SCHEMA` + `search_path` + 3-part
   `schema.table.col` resolution. Live PG 19.0 (`uuid_timestamptz.sql` 34/0, `sequences.sql` 126/0,
   `schemas.sql` 88/0; 42 files / 3,831 checks total) and 14 newly enabled upstream SQLAlchemy
   classes (50 total / 416 passed, including `UuidTest`, `NativeUUIDTest`, `DateTimeTZTest`,
   `HasSequenceTest`, `SequenceTest`, `IdentityColumnTest`, `SameNamedSchemaTableTest`) pass 100%.
6. **ADRs, documentation, and 100% green hosted CI — MET:** Recorded accepted ADRs `ADR-0093`
   through `ADR-0096`, synced `README.md`, `docs/postgresql-compatibility.md` (closed `DIFF-08`,
   PCI scorecard raised from **81.5%** to **87.1%** across the unchanged 62-item rubric), and
   verified 100% green hosted `CI`, `Records`, `Deploy demo`, and full 17-job `nightly.yml`
   ([run 50682135657](https://github.com/rizzhq/rizzdb/actions/runs/50682135657) on `f866332`:
   `full`, `storage-column`, `lsm-tiny`, `pg-compat`, `orm-compat`, `differentials`,
   `sanitizers-asan`, `sanitizers-tsan`, `sim`, `fuzz-smoke`, `miri`, `ltm-oracle`, `blackbox`,
   `pg-drivers`, `real-fs-crash`, `macos-smoke`, `build-artifacts` all green).

## Retrospective

- **What went well:**
  - Running live PostgreSQL 19.0 (`verify-pg-compat.py`) and unmodified upstream
    `sqlalchemy.testing.suite` (`verify-orm-compat.py`) immediately surfaced subtle dialect bugs
    before push (e.g., `CURRENT_SCHEMAS` OID `1009`, `TIMESTAMPTZ` `22007` vs `22P02`,
    `RETURNING schema.table.col` binding, `EngineInner::mutate_sequence_durable` missing
    `push_history`).
  - The `ADR-0085` resource oracle (`rizzdb-bench::resource`) in `nightly.yml` caught a real 20×
    per-batch memory undercharge in `WITH RECURSIVE` single-row fixpoint loops; coalescing into
    1,024-row chunks dropped peak heap on the reproducer from >48 MiB to 2.1 MiB.
  - `sqlstate_doc_parity` kept `docs/postgresql-compatibility.md` honest by catching a dropped
    `23502` note and forcing live server probes for the new `55000` and `428C9` SQLSTATEs.
- **Friction logged for triage (`docs/suggestions.md`, 4 open entries):**
  - `rizzdb-bench::resource` push-CI smoke only runs `WideRows` cases (`0,1,2,6`), so the
    `WITH RECURSIVE` heap blowup waited for a full `nightly.yml` round-trip.
  - Pre-existing `ServerConfig::default()` (hardcoded port `5432`) in `pgwire_basic.rs` collided
    with a second `ServerConfig::default()` test under parallel CI nextest.
  - `validate_skip_tags` checks file existence of `planned:ISS-XXXX` but not whether the issue is
    still open, allowing stale skip tags pointing to closed issues.
  - `nextest ci` slow-timeout flagged 4 `pgwire_basic` tests under full-workspace parallel load.

