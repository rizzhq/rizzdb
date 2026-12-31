# ADR-0096 — Native UUID and TIMESTAMPTZ, COPY TO STDOUT, Persistent Schemas, and Sequences

- **Status:** accepted
- **Created:** 2026-12-20
- **Amends:** [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md), [ADR-0056](0056-catalog-persistence-for-sql-defaults-and-check.md), [ADR-0057](0057-virtual-pg-catalog-and-information-schema-views.md), [ADR-0058](0058-layered-sql-dialect-postgresql-compatibility.md)
- **Amended by:** [ADR-0097](0097-unified-sqlsession-state-machine-in-rizzdb-query.md), [ADR-0098](0098-native-uuid-values-3-tier-sql-coercion-and.md), [ADR-0099](0099-id-based-catalog-dependency-graph-view-expansion.md), [ADR-0103](0103-engine-scoped-sql-plan-and-write-template-caches.md), [ADR-0104](0104-native-binary-arrayval-order-preserving-array.md), [ADR-0111](0111-pre-derived-scram-sha-256-plus-verifiers-anti.md), [ADR-0128](0128-session-timezone-with-embedded-iana-tzdb-and.md)
- **Related:** [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md)

## Context

PostgreSQL ORMs, drivers, and ETL tools rely on four foundational capabilities that were previously
stubbed or absent in RizzDB: native `UUID` and `TIMESTAMPTZ` wire/storage types (OIDs 2950/1184),
streaming `COPY ... TO STDOUT` export, multi-schema namespaces (`CREATE/DROP SCHEMA` +
`search_path`), and persistent sequences (`SERIAL`/`IDENTITY` + non-transactional `nextval`/`setval`
with per-session `currval`/`lastval`). Adding them requires durable WAL/checkpoint catalog encoding
without breaking forward/backward WAL format gates or existing single-schema plan caching.

## Decision

1. **Native `UUID` and `TIMESTAMPTZ` types:** Add `DataType::Uuid` (pgwire OID `2950`, `UUID[]`
   `2951`, WAL type tag `13`, stored physically as canonical lowercase RFC 4122 text / 16-byte
   binary on wire) and `DataType::Timestamptz` (OID `1184`, `TIMESTAMPTZ[]` `1185`, WAL type tag
   `14`, normalized to UTC microseconds with `+00` text formatting and PostgreSQL 2000-01-01 epoch
   int64 binary encoding). Add `gen_random_uuid()` via `Resources::random_u64`.
2. **Streaming `COPY ... TO STDOUT`:** Implement PostgreSQL v3 `CopyOutResponse` (`'H'`),
   64 KiB chunked `CopyData` (`'d'`), and `CopyDone` (`'c'`) over `PreparedSql::stream_query` for
   both `COPY [schema.]table [(cols)] TO STDOUT` and `COPY (SELECT ...) TO STDOUT` in text and CSV
   formats (`HEADER`, `DELIMITER`, `NULL`, `QUOTE`, `ESCAPE`, `FORCE_QUOTE`, `ENCODING`).
3. **WAL Catalog v10 (`CATALOG_KIND_VERSION_10`) for schemas and sequences:** Append five catalog
   change tags (`16..=20`: `CreateSchema`, `DropSchema`, `CreateSequence`, `AlterSequence`,
   `DropSequence`) replayed identically across WAL recovery and checkpoint `CatalogHistory`.
   - Canonical object keys remain bare names in `public` (`"t"`) and `"schema.name"` in user
     schemas via `split_schema_name` / `make_schema_key`, keeping zero migration cost for existing
     `public` databases.
   - `SequenceDef` stores `owned_by: Option<(String, String)>` and `identity: Option<IdentityKind>`
     (`Always` / `ByDefault`), avoiding `ColumnDef` binary format churn while driving
     `pg_attribute.attidentity`, `pg_attrdef` suppression, `DROP TABLE` cascade,
     `TRUNCATE ... RESTART IDENTITY`, and `GENERATED ALWAYS` (`428C9`) enforcement.
   - Committed `nextval`/`setval` execute non-transactionally via `EngineInner::mutate_sequence_durable`
     (appending `CatalogChange::AlterSequence` marked `value_only = true` to WAL and `CatalogHistory`),
     so advances survive `ROLLBACK` and restart without tripping FCW 1 conflicts on unrelated
     transactional DDL. Per-session `currval`/`lastval` state (`SessionSeqState`) lives on each
     connection/session and is cleared by `DISCARD SEQUENCES` / `DISCARD ALL`.
   - `Statement` carries the active `search_path` and `SessionSeqState`; global plan caching and
     statement memos are bypassed whenever non-default `search_path` or multiple user schemas exist.

## Alternatives considered

- **Storing `UUID` / `TIMESTAMPTZ` as aliases for `TEXT` / `TIMESTAMP`:** Rejected because drivers
  (`psycopg`, `sqlx`, `pg`) and SQLAlchemy dispatch codecs on pgwire OIDs (`2950`, `1184`) and
  reject mismatched OIDs in binary mode and reflection.
- **Separate sequence WAL record kind instead of `CatalogChange` v10:** Rejected because folding
  sequences into `CatalogHistory` gives atomic `CREATE TABLE ... SERIAL`, `DROP TABLE` cascade,
  `DROP SCHEMA CASCADE`, transactional `CREATE/ALTER/DROP SEQUENCE`, and checkpoint snapshot
  consistency with one unified replay path.

## Consequences

- `sqlalchemy-upstream` expands from 33 to 50 unmodified upstream suites (`UuidTest`,
  `NativeUUIDTest`, `DateTimeTZTest`, `HasSequenceTest`, `SequenceTest`, `Identity*`, `ReturningTest`,
  `InsertBehaviorTest`, `TableDDLTest`, `SameNamedSchemaTableTest`) with 0 failures.
- Every `nextval`/`setval` on a committed sequence appends a small `AlterSequence` WAL record;
  high-throughput sequence batching (`CACHE > 1` pre-allocation) can be added later inside
  `EngineInner` without changing the WAL v10 format or SQL semantics.

## Amendments

### 2026-12-22 — [ADR-0097](0097-unified-sqlsession-state-machine-in-rizzdb-query.md)

Centralizes per-session `SessionSeqState` and `SessionGucs` (`search_path`) inside `rizzdb_query::SqlSession`.

### 2026-12-22 — [ADR-0098](0098-native-uuid-values-3-tier-sql-coercion-and.md)

Replaces `Value::Text` UUID backing with 16-byte `Value::Uuid([u8; 16])` on `PhysicalType::I128` (WAL value tag 17).

### 2026-12-22 — [ADR-0099](0099-id-based-catalog-dependency-graph-view-expansion.md)

Persists `SequenceDef::owned_by_id: Option<(TableId, ColumnId)>` and enforces 2-phase `RESTRICT`/`CASCADE` across `DROP SCHEMA` and `DROP SEQUENCE`.

### 2026-12-23 — [ADR-0103](0103-engine-scoped-sql-plan-and-write-template-caches.md)

Bypasses plan/write-shape caching whenever multiple user schemas exist unless `search_path` is single-schema default.

### 2026-12-23 — [ADR-0104](0104-native-binary-arrayval-order-preserving-array.md)

Separates `DataType::Timestamptz` runtime values into a distinct `Value::Timestamptz(TimestampMicros)` variant.

### 2026-12-23 — [ADR-0111](0111-pre-derived-scram-sha-256-plus-verifiers-anti.md)

Switches `COPY ... TO STDOUT` (`handle_copy_to_stdout`) buffers to `BoundedAlloc`-metered `TrackedBuf`.

### 2026-12-30 — [ADR-0128](0128-session-timezone-with-embedded-iana-tzdb-and.md)

Generalizes `TIMESTAMPTZ` text formatting and parsing from fixed `+00` UTC to the active session `TimeZone`.
