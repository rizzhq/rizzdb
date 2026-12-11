---
id: ISS-gfb5
title: "Real-world ORM and PostgreSQL software compatibility verification suite"
status: done
priority: P1
milestone: MS-0020
depends: [ISS-2wpb, ISS-47m6, ISS-r6mz, ISS-c4ve, ISS-ts8q, ISS-fwmy]
created: 2026-12-11
closed: 2026-12-11
---

# ISS-gfb5 — Real-world ORM and PostgreSQL software compatibility verification suite

## Goal

Unit tests and synthetic SQL queries are not enough to prove drop-in PostgreSQL compatibility for
real applications. Clone/install real upstream PostgreSQL ORMs and PostgreSQL-backed software and
run real-world test suites directly against live `rizzdb-server`:

- Verify mainstream ORMs (e.g., Drizzle, Prisma, SQLAlchemy, Diesel, `sqlx`) covering schema
  introspection, migrations, CRUD, `FOREIGN KEY` relations, `ON CONFLICT` upserts, `RETURNING`,
  nested `SAVEPOINT` transactions, and connection pooling;
- Identify and run compatible subsets of real upstream ORM / PostgreSQL client / open-source PG
  application test suites against `rizzdb-server`, logging or fixing concrete dialect/protocol gaps
  discovered in practice;
- Package a repeatable verification harness under `scripts/` (and CI/nightly coverage where feasible)
  reporting exact pass/skip/fail compatibility status per ORM/client.

## Behavior

Added a repeatable live-server ORM & PostgreSQL client verification harness
(`scripts/verify-orm-compat.py`) and fixed every concrete dialect and pgwire protocol gap uncovered
while running unmodified upstream and end-to-end ORM test suites against a live release
`rizzdb-server`:

- **pgwire & transaction lifecycle (`crates/rizzdb-server/src/protocol.rs`):**
  - `SHOW TRANSACTION ISOLATION LEVEL` (queried by SQLAlchemy's PostgreSQL dialect initialization).
  - DDL (`CREATE TABLE`, `DROP TABLE`, `CREATE INDEX`, etc.) executed inside explicit pgwire
    `BEGIN ... COMMIT` blocks (used by SQLAlchemy `Base.metadata.create_all`, Drizzle migrations,
    and `pytest` fixtures): commits prior snapshot writes, clears savepoints, executes DDL on the
    engine, and reopens the explicit transaction automatically.
- **SQL grammar, binding & type inference (`crates/rizzdb-sql/src/{parser.rs,binder.rs,describe.rs}`, `crates/rizzdb-core/src/types.rs`):**
  - Parameterized and expression `LIMIT <expr|ALL>` / `OFFSET <expr> [ROW|ROWS]` in either order
    with `Int64` parameter type inference (`LIMIT $1 OFFSET $2`).
  - 3-part `schema.table.column` references (`public.*`, `pg_catalog.*`, `information_schema.*`)
    disambiguated ahead of JSON path rewriting.
  - `LIKE` / `ILIKE ... ESCAPE <expr>` and `CAST(expr AS [pg_catalog.]REGCLASS)`.
  - Constant-folding `CAST(<literal> AS <type>)` in `JOIN ON` equality binding and scalar-subquery
    return-type inference in `describe` (avoiding `Int64` fallback on `CASE WHEN ... THEN (SELECT ...)`).
  - `SERIAL` / `BIGSERIAL` / `SMALLSERIAL` SQL type aliases and string-literal `DEFAULT` coercion
    (`DEFAULT '18'`, `DEFAULT '0.00'`) in `CREATE TABLE`.
- **Catalog & scalar functions (`crates/rizzdb-query/src/sql/{mod.rs,expr_eval.rs,pg_catalog.rs}`, `crates/rizzdb-core/src/types.rs`):**
  - Added `to_regtype`, `to_regclass`, `to_regnamespace`, `pg_collation_is_visible`,
    `json_build_object` / `jsonb_build_object` (using `Value::format_json_number` inside
    `types.rs` per `ADR-0026`), and empty `pg_opclass` / `pg_sequence` virtual catalog views.

## Tests

- `crates/rizzdb-query/tests/fast/sql/ddl_dml.rs`
  (`orm_dialect_extensions_limit_escape_json_and_three_part_refs`): covers `SERIAL`, string-literal
  `DEFAULT` coercion, parameterized/expression `LIMIT`/`OFFSET`, `LIKE`/`NOT LIKE ... ESCAPE`,
  3-part `schema.table.column`, `to_regtype`/`to_regclass`, and `json_build_object`.
- `crates/rizzdb-server/tests/suite/pgwire_basic.rs`
  (`pgwire_show_isolation_level_and_ddl_in_txn`): covers `SHOW TRANSACTION ISOLATION LEVEL` and
  DDL inside explicit `BEGIN ... COMMIT` blocks over pgwire.
- `scripts/verify-orm-compat.py`: repeatable 6-suite harness launching live
  `target/release/rizzdb-server` instances for unmodified upstream `sqlalchemy.testing.suite`,
  SQLAlchemy 2.x Declarative ORM + `inspect()`, Drizzle ORM (`drizzle-orm/node-postgres`), Rust
  `sqlx` (`PgPool`), `psql 16`, and `psycopg` v3 + `psycopg_pool`.

## Outcome

Verified against live release `target/release/rizzdb-server` via
`python3 scripts/verify-orm-compat.py --server-bin target/release/rizzdb-server --node-modules /tmp/rizzdb-orm-node/node_modules`:

| Suite | Passed | Skipped | Failed | Time (s) | Notes |
| --- | ---: | ---: | ---: | ---: | --- |
| `sqlalchemy-upstream` | 111 | 40 | 0 | 4.18 | Unmodified upstream `sqlalchemy.testing.suite` (`CTETest`, `RowFetchTest`, `CompoundSelectTest`, `ExistsTest`, `ExpandingBoundInTest`, `FetchLimitOffsetTest`, `LikeFunctionsTest`, `OrderByLabelTest`, `BooleanTest`, `DateTest`, `DateTimeTest`, `IntegerTest`, `SimpleUpdateDeleteTest`); 35 upstream-skipped + 5 deselected (2 PK-less table tests; 3 parenthesized-`UNION` tests covered by `ISS-hxbe`). |
| `sqlalchemy-orm` | 9 | 3 | 0 | 0.55 | Declarative `create_all`, `inspect()` (`get_schema_names`, `get_table_names`, `get_columns`, `get_check_constraints`, `get_foreign_keys`), CRUD/relationships, `ON CONFLICT ... RETURNING`, nested `SAVEPOINT`, `CHECK`/`FK` `CASCADE`, `QueuePool`. 3 skipped reflection methods (`get_pk_constraint`, `get_unique_constraints`, `get_indexes`: require `array_agg(... ORDER BY ...)` + `unnest`) tracked in `ISS-bkqg`. |
| `drizzle` | 9 | 0 | 0 | 1.11 | Drizzle ORM 0.45.4 + `pg.Pool`: DDL, CRUD, `INNER JOIN`, `LIMIT`/`OFFSET`, `onConflictDoUpdate`/`onConflictDoNothing` + `returning()`, nested `db.transaction` (`SAVEPOINT`), FK `CASCADE`, `NUMERIC`/`DATE`/`JSON`, `information_schema` introspection. |
| `sqlx` | 6 | 0 | 0 | 52.07 | Rust `sqlx::PgPool`: prepared statements, parameterized `LIMIT`/`OFFSET`, `ON CONFLICT ... RETURNING`, nested `SAVEPOINT`s, FK `CASCADE`/`RESTRICT`, streaming `fetch()`, `pg_catalog`/`information_schema` introspection. |
| `psql` | 9 | 0 | 0 | 0.15 | `psql 16`: `\dt`, `\dn`, `\di`, `\d users`, `\d orders`, `\copy` text & CSV, `SAVEPOINT`, `UNION`. |
| `psycopg` | 5 | 0 | 0 | 0.14 | `psycopg 3.3` + `psycopg_pool`: concurrent pooled reads/writes, `copy()` text/CSV, `TypeInfo` queries, catalog queries. |
| **TOTAL** | **149** | **43** | **0** | **58.20** | All 6 suites passed with 0 failures. |

Follow-up gaps tracked:
- `ISS-bkqg` (`MS-0023`): `array_agg(... ORDER BY ...)` and `unnest`/`generate_subscripts` SRFs for
  remaining SQLAlchemy index/PK/unique reflection methods.
- `ISS-hxbe` (`MS-0023`): parenthesized `UNION` branches (`(SELECT ... LIMIT 1) UNION (...)`).

Verification: `scripts/check-closeout.py --fast` green (1415/1415 ci tests) and
`CHECK_SCRIPTS_SKIP_SHELLCHECK=1 python3 scripts/check-scripts.py` green (`ruff` + `py_compile` +
20 script unit test modules; shellcheck not run).
