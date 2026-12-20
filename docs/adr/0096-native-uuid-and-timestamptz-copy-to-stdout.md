---
id: ADR-0096
title: "Native UUID and TIMESTAMPTZ, COPY TO STDOUT, Persistent Schemas, and Sequences"
status: accepted
created: 2026-12-20
issues: [ISS-6bgk]
---

# ADR-0096 — Native UUID and TIMESTAMPTZ, COPY TO STDOUT, Persistent Schemas, and Sequences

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
