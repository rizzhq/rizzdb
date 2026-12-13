---
id: ADR-0058
title: "Layered SQL dialect, PostgreSQL compatibility boundary, and multi-protocol server"
status: accepted
created: 2026-12-11
issues: [ISS-b5rm, ISS-fdw8, ISS-6v2t]
---

# ADR-0058 — Layered SQL dialect, PostgreSQL compatibility boundary, and multi-protocol server

## Context

`MS-0020` established drop-in PostgreSQL v3.0 wire compatibility, `COPY FROM STDIN`, pooler session
commands, virtual `pg_catalog`/`information_schema` introspection (`ADR-0057`), and verified ORM
support (SQLAlchemy, Drizzle, `sqlx`, `psql`, `psycopg`). Strong PostgreSQL compatibility removes
adoption friction by unlocking existing drivers, ORMs, and BI tools — yet promising 100% PostgreSQL
cloning would constrain RizzDB's single-node HTAP + Search architecture (LSM/column storage without
`VACUUM`, explicit primary keys, built-in full-text/facet indexes, and future columnar or search
transports).

We need an explicit architectural boundary now so PostgreSQL compatibility accelerates adoption
without leaking into the storage engine or causing SQL syntax conflicts with RizzDB-native features.

## Decision

1. **Strict three-layer separation (PostgreSQL never enters the core):**
   - **Layer 0 — Engine core (`rizzdb-core`, `rizzdb-log`, `rizzdb-lsm`, `rizzdb-index`,
     `rizzdb-txn`, `rizzdb`):** Completely PostgreSQL-agnostic MVCC, LSM/column storage, and index
     engine. No PostgreSQL OIDs, catalog tables, wire framing, or PG-specific isolation semantics
     may leak below `rizzdb-sql` / `rizzdb-query` (type-to-OID metadata stays a pure formatting
     method in `rizzdb-core` per `ADR-0026`).
   - **Layer 1 — RizzDB SQL (`rizzdb-sql`, `rizzdb-query`):** A single coherent SQL dialect rooted
     in standard SQL with PostgreSQL conventions (`$1`, `::`, `->`/`->>`, `ILIKE`, `ON CONFLICT`,
     `RETURNING`, `COPY`) plus **syntactically non-conflicting** RizzDB-native extensions
     (`WITH (storage = 'column')`, `USING BITMAP (... BANDS ...)`, `USING FULLTEXT`, `fts_match()`,
     `bm25()`). We do **not** split the SQL parser into competing dialect flags; new RizzDB SQL
     syntax must never collide with standard SQL/PG grammar (e.g., 3-part `a.b.c` belongs to
     `schema.table.column`, preferring PG `->`/`->>` for JSON paths).
   - **Layer 2 — PostgreSQL compatibility adapter (`rizzdb-server` + `pg_catalog.rs` overlay):**
     Sits on top of Layer 1 to provide the default client wire protocol (`pgwire` v3.0), virtual
     `pg_catalog` / `information_schema` views (`ADR-0057`), PG catalog helper functions
     (`to_regtype`, `::regclass`, `pg_get_expr`, etc.), and pooler session GUC handling.
2. **PostgreSQL-compatible, not a PostgreSQL clone:**
   - RizzDB explicitly rejects features that conflict with its core architecture with clear errors
     (`SQLSTATE 0A000` / schema errors) rather than faking them: tables without `PRIMARY KEY`,
     physical `ctid` / `VACUUM` semantics, `PL/pgSQL` stored procedures/triggers, PostgreSQL `.so`
     C extensions, and row-level locking (`SELECT FOR UPDATE`) or `SERIALIZABLE` SSI guarantees
     when the engine provides Snapshot Isolation with first-committer-wins.
   - Where soft ORM/pooler emulation exists (ignored no-op `SET` GUCs, non-transactional DDL inside
     `BEGIN ... COMMIT`), it remains confined to Layer 2 and may expose a server-level strictness
     switch (`pg` vs. `strict`) without splitting Layer 1 SQL grammar.
   - The living feature-by-feature compatibility matrix is maintained in
     [docs/postgresql-compatibility.md](../postgresql-compatibility.md).
3. **Default client protocol = `pgwire`, multi-protocol server architecture:**
   - `pgwire` v3.0 is the default client protocol of `rizzdb-server`.
   - Because Layer 2 is decoupled from Layer 0/1, `rizzdb-server` remains free to expose additional
     protocols alongside `pgwire` over the same `Engine` when workloads outgrow row-oriented wire
     framing (e.g., an internal binary protocol for WAL replication in `MS-0025`, Arrow Flight SQL
     for high-throughput columnar analytics, or a single-round-trip HTTP/JSON Search+Facets API).

## Consequences

- Applications can mix mainstream PostgreSQL ORMs and RizzDB-native HTAP/Search features on the same
  database and connection with zero mode switching.
- Future SQL features (`MS-0023` and beyond) must check grammar compatibility against standard SQL /
  PostgreSQL and update [docs/postgresql-compatibility.md](../postgresql-compatibility.md) as items
  move from planned to supported.
- Non-goals are documented up front so users never confuse ORM-adapter convenience with PostgreSQL
  internals.

## Amendments

### 2026-12-11, ISS-b5rm

Decision 2 no longer lists tables without `PRIMARY KEY` as a non-goal: RizzDB now supports keyless
tables natively via optional `Tree::Keys` (`ADR-0059`), leaving `Tree::Keys` empty and preserving
`RowId`-based MVCC Snapshot Isolation and multiset SQL semantics without introducing PostgreSQL
`ctid` or hidden columns.

### 2026-12-12, ISS-fdw8

Decision 2's Layer-2 ORM compatibility for non-transactional catalog DDL inside explicit
`BEGIN ... COMMIT` blocks is tightened so catalog DDL never silently commits prior DML:
- When the active explicit transaction has uncommitted DML writes (`Txn::has_writes()`) or active
  savepoints, catalog DDL (`CREATE`/`DROP`/`ALTER`) is rejected **before** committing anything with
  `SQLSTATE 25001` (`active_sql_transaction`), transitioning the transaction to aborted (`25P02`) so
  `ROLLBACK` (or `COMMIT` on an aborted transaction) leaves zero prior DML committed and
  `ROLLBACK TO SAVEPOINT` recovers cleanly to the savepoint without executing the DDL.
- When no uncommitted writes and no active savepoints exist (e.g. ORM migration blocks such as
  `BEGIN; CREATE TABLE ...; CREATE INDEX ...; COMMIT;` or `BEGIN; SELECT ...; CREATE TABLE ...;`),
  the read-only snapshot is dropped without committing, the auto-commit catalog DDL executes, and a
  fresh snapshot is opened only if the DDL succeeds.

### 2026-12-13, ISS-6v2t

Unified PostgreSQL identifier case-folding across Layer 1 (`rizzdb-sql`, `rizzdb-query`) and
Layer 2 (`rizzdb-server` `COPY` and `pg_catalog`/`information_schema`):
- Unquoted identifiers fold to ASCII lowercase at parse time (`parse_ident` in `rizzdb-sql` and
  `rizzdb-server/src/copy.rs`), while double-quoted identifiers preserve exact case (rejecting
  empty `""`).
- Catalog lookups, column uniqueness, `CHECK` column references, SQL binding, aliases, CTEs, and
  index names all compare with exact (`==`) matching so `CREATE TABLE Foo (ID INT)` resolves
  unquoted `foo`/`FOO` and `id`/`ID`, rejects `"Foo"` (`42P01`) and `"ID"` (`42703`), and allows
  quoted `"Mixed"` / `"Col"` to coexist with lowercase `col`.
- Expanded `pgwire` `SQLSTATE` mapping so user-facing schema, DML, type, and limit errors map to
  standard PostgreSQL classes (`22001`, `42P01`, `42701`, `42704`, `42804`, `42601`, `42P16`,
  `2BP01`, `25006`, `0A000`, `54000`, `53000`) instead of `XX000`.

