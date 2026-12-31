# ADR-0057 — Virtual pg_catalog and information_schema views over MVCC snapshots

- **Status:** accepted
- **Created:** 2026-12-11
- **Amended by:** [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md), [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md), [ADR-0093](0093-persisted-sql-views-set-operations-and-recursive.md), [ADR-0095](0095-native-sql-arrays-ordered-set-aggregates-and-set.md), [ADR-0096](0096-native-uuid-and-timestamptz-copy-to-stdout.md), [ADR-0109](0109-transactional-guc-stack-unified-constraints-and.md), [ADR-0130](0130-user-defined-enum-types-storage-ordering-oids.md), [ADR-0131](0131-partial-and-expression-ordered-indexes-ir-purity.md), [ADR-0132](0132-catalog-wal-v15-persisted-object-comments-and-fk.md)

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
   - Built-in types: standard PostgreSQL type OIDs (`16`, `17`, `20`, `25`, `114`, `701`, `1082`, `1114`, `1700`, etc.) supplied by `DataType` methods in `rizzdb-core` ([ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md)).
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

## Amendments

### 2026-12-15 — [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md)

Exposes virtual `pg_catalog` and `information_schema` views as `Storage` scan sources in `rizzdb-exec`.

### 2026-12-18 — [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md)

Exposes the real catalog `IndexDef` for `<table_name>_pkey` in `pg_catalog` and `information_schema` instead of synthetic `_pkey` rows.

### 2026-12-20 — [ADR-0093](0093-persisted-sql-views-set-operations-and-recursive.md)

Exposes persisted views across `pg_class` (`relkind = 'v'`), `pg_attribute`, `pg_views`, and `information_schema`.

### 2026-12-20 — [ADR-0095](0095-native-sql-arrays-ordered-set-aggregates-and-set.md)

Exposes `pg_index.indkey`/`indclass`, `pg_constraint.conkey`/`confkey`, and `pg_class.reloptions` as native SQL arrays and populates `_type` rows in `pg_type`.

### 2026-12-20 — [ADR-0096](0096-native-uuid-and-timestamptz-copy-to-stdout.md)

Exposes user schemas in `pg_namespace` and persistent sequences/identity columns across `pg_sequences`, `pg_class`, and `pg_attribute`.

### 2026-12-23 — [ADR-0109](0109-transactional-guc-stack-unified-constraints-and.md)

Replaces `* 1000` synthetic OID strides with disjoint 64-bit tagged OIDs, preserves explicit `public.` qualification, and quotes catalog defs via canonical quoters.

### 2026-12-30 — [ADR-0130](0130-user-defined-enum-types-storage-ordering-oids.md)

Exposes `pg_catalog.pg_enum`, dynamic enum/array rows in `pg_type` (`ENUM_OID_BASE = 200_000`), and `udt_name` in `information_schema.columns`.

### 2026-12-30 — [ADR-0131](0131-partial-and-expression-ordered-indexes-ir-purity.md)

Exposes expression slots (`indkey = 0`) and deparsed `indexprs`/`indpred` in `pg_catalog.pg_index` while excluding them from `pg_constraint`.

### 2026-12-31 — [ADR-0132](0132-catalog-wal-v15-persisted-object-comments-and-fk.md)

Materializes `pg_catalog.pg_description` and `obj_description`/`col_description`/`shobj_description` from persisted catalog comments.
