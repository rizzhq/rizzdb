---
id: ADR-0057
title: "Virtual pg_catalog and information_schema views over MVCC snapshots"
status: accepted
created: 2026-12-11
issues: [ISS-c4ve]
---

# ADR-0057 — Virtual pg_catalog and information_schema views over MVCC snapshots

## Context

PostgreSQL ORMs, drivers, and CLI tools (`psql \dt`/`\d`, SQLAlchemy, Drizzle, Prisma, Diesel, `sqlx`)
introspect live schemas by running standard SQL `SELECT` queries (with `JOIN`, `WHERE`, `ORDER BY`,
subqueries, and `PreparedSql::describe`) against `pg_catalog.*` and `information_schema.*`, along
with PostgreSQL catalog functions (`version()`, `current_schema()`, `format_type()`, `pg_get_expr()`,
`pg_get_constraintdef()`, `pg_get_indexdef()`, `pg_table_is_visible()`, `pg_get_userbyid()`).

Persisting shadow copies of system tables on disk would duplicate catalog state, add write-path
synchronization complexity, and risk drift across DDL and crash recovery.

## Decision

1. **Snapshot-derived virtual overlay (`CatalogReader`):** Expose `pg_catalog` and `information_schema`
   as read-only virtual tables synthesized on demand from the active [`Reader::live_tables`] and
   [`Reader::indexes_of`] MVCC snapshot via a `CatalogReader<'a, R>` overlay in `rizzdb-query`.
   Virtual tables use a reserved `TableId` range (`0xFFFF_0000..`) that never collides with real user
   tables or `VirtualReader` CTE/subquery IDs, so full SQL planning, joins, CTEs, subqueries, and
   Extended Query `Describe` work identically on catalog and user tables with zero storage footprint.
2. **Deterministic synthetic OID space:** Assign stable integer OIDs derived directly from RizzDB's
   catalog IDs within a snapshot:
   - Namespaces: `11` (`pg_catalog`), `2200` (`public`), `13100` (`information_schema`).
   - Built-in types: standard PostgreSQL type OIDs (`16`, `17`, `20`, `25`, `114`, `701`, `1082`, `1114`, `1700`, etc.) supplied by `DataType` methods in `rizzdb-core` (`ADR-0026`).
   - User tables (`relkind = 'r'`): `100_000 + TableId`.
   - Primary-key indexes (`relkind = 'i'`): `200_000 + TableId`; secondary indexes: `300_000 + IndexId`.
   - Constraints (`pg_constraint`): PK `400_000 + TableId`, unique `500_000 + IndexId`, check `600_000 + TableId * 1000 + k`, foreign key `700_000 + TableId * 1000 + k`.
   - Defaults (`pg_attrdef`): `800_000 + TableId * 1000 + attnum`.
3. **Schema qualification and PG SQL idioms:** Normalize `public.<ident>` to `<ident>` across DDL/DML/queries;
   route `pg_catalog.<view>` (and unqualified `pg_*` views) and `information_schema.<view>` to
   `CatalogReader`; support `pg_catalog.<func>(...)`, comma-separated `FROM` cross joins, POSIX regex
   operators (`~`, `!~`, `~*`, `!~*`, `OPERATOR(pg_catalog.~)`), `COLLATE`, `= ANY(ARRAY[...])`, and
   standard PostgreSQL type spellings (`VARCHAR(n)`, `DOUBLE PRECISION`, `INT2/4/8`, `JSONB`, `OID`, etc.).

## Consequences

- Zero extra WAL records, manifest entries, or DDL write overhead; introspection always reflects the
  caller's exact MVCC catalog snapshot.
- Virtual tables are read-only; attempts to `INSERT`/`UPDATE`/`DELETE`/`DROP` them fail as unknown
  mutable tables in `Txn`.
- Array-typed PG catalog columns (`pg_index.indkey`, `pg_constraint.conkey`, `confkey`) are surfaced
  as PostgreSQL-formatted text (`"1 2"` / `"{1,2}"`) until native SQL array types exist.
