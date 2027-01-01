# ADR-0058 — Three-layer SQL dialect and PostgreSQL compatibility boundary

- **Status:** accepted
- **Created:** 2026-12-11
- **Related:** [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md), [ADR-0082](0082-row-locks-in-a-lock-table-of-the-transaction.md), [ADR-0125](0125-typed-queryerrorkind-cancelkind-and-single.md), [ADR-0135](0135-pgwire-default-and-multi-protocol-server.md)

## Context

Drop-in PostgreSQL client, driver, and ORM compatibility removes adoption friction, yet cloning
PostgreSQL internals would constrain RizzDB's single-node HTAP + Search architecture (LSM/column
storage without `VACUUM`, built-in bitmap/full-text indexes, Snapshot Isolation with
first-committer-wins). We need an explicit boundary so PostgreSQL compatibility accelerates
adoption without leaking into the storage engine or creating competing SQL dialect modes.

## Decision

Enforce a strict three-layer separation — **PostgreSQL-compatible, not a PostgreSQL clone**:

1. **Layer 0 — Engine core (`rizzdb-core` through `rizzdb-txn`):** Completely PostgreSQL-agnostic
   MVCC, LSM/column storage, and index engine. No PostgreSQL OIDs, catalog tables, wire framing, or
   PG-specific storage semantics enter below `rizzdb-sql` / `rizzdb-query` (OID mapping stays a
   pure formatting helper).
2. **Layer 1 — Single coherent RizzDB SQL (`rizzdb-sql`, `rizzdb-query`):** Standard SQL with
   PostgreSQL conventions (`$1`, `::`, `->`/`->>`, `ILIKE`, `ON CONFLICT`, `RETURNING`, `COPY`)
   plus syntactically non-conflicting RizzDB-native extensions (`WITH (storage = 'column')`,
   `USING BITMAP`, `USING FULLTEXT`, `fts_match()`, `bm25()`). The parser never splits into
   competing dialect flags.
3. **Layer 2 — PostgreSQL compatibility adapter (`rizzdb-server`, `pg_catalog`):** Sits above Layer
   1 to provide `pgwire` v3.0, virtual `pg_catalog`/`information_schema` views, and pooler GUC
   compatibility. Features incompatible with the core architecture (physical `ctid`/`VACUUM`,
   `PL/pgSQL`, `.so` C extensions) fail explicitly with clear `SQLSTATE` errors rather than silent
   emulation.

## Alternatives considered

- **Full PostgreSQL behavioral clone:** Forces heap/VACUUM and extension semantics onto an
  LSM/column HTAP engine.
- **Separate SQL dialect modes (`--dialect=pg` vs. `--dialect=rizzdb`):** Fractures the parser,
  doubling test surface and preventing applications from mixing ORMs with native HTAP/search
  queries on one connection.

## Consequences

- Applications mix PostgreSQL ORMs and RizzDB-native HTAP/search clauses on the same connection
  without mode switching.
- New SQL syntax must remain grammar-compatible with standard SQL / PostgreSQL, and intentional
  compatibility boundaries are tracked in
  [PostgreSQL Compatibility](../user/reference/postgresql-compatibility.md).

*Current specification:* [SQL & Type System](../internals/sql-and-types.md).
