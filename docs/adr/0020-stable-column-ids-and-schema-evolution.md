# ADR-0020 — Stable column identifiers and schema evolution

- **Status:** accepted
- **Created:** 2026-11-02
- **Amends:** [ADR-0002](0002-logical-only-wal.md), [ADR-0012](0012-catalog-ddl-and-manifest.md)
- **Amended by:** [ADR-0025](0025-encoded-keys-and-composite-primary-keys.md), [ADR-0027](0027-partial-column-update-records.md), [ADR-0030](0030-online-index-build-and-representation-drops.md), [ADR-0035](0035-resident-projections-retired.md), [ADR-0056](0056-catalog-persistence-for-sql-defaults-and-check.md), [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md), [ADR-0099](0099-id-based-catalog-dependency-graph-view-expansion.md), [ADR-0131](0131-partial-and-expression-ordered-indexes-ir-purity.md)
- **Related:** [ADR-0004](0004-timestamps-and-identifiers.md)

## Context

`ColumnId` is a column's position in `TableDef.columns`. Segments, projections, indexes and
plans refer to it. Dropping a column would shift positions under persisted on-disk runs and segments.

## Decision

- `ColumnId` becomes a permanent identifier assigned at `CREATE TABLE` or `ADD COLUMN`, never
  reused. Implementation: `ColumnId` is the index into an **append-only slot list**;
  `TableDef.columns` never removes or reorders a slot, and a dropped column keeps its slot with
  a dropped flag. Rows and WAL after-images stay positional over slots (a dropped slot holds
  `Null`); every record carries a `catalog_version` (the latest at commit time, which equals
  the writer's snapshot version for every table it wrote, because a transaction whose
  snapshot predates a column change of such a table fails with `SchemaChanged`), which gives
  its schema. A slot index is still a position, but in an append-only list that only grows:
  "no longer the column's position" means no longer the position among *live* columns, which
  this satisfies.
- Supported initially as metadata-only catalog records: **add column** with a default (data
  written earlier reads the default; segments and runs record their schema version),
  **rename column**, **drop column** (projections and indexes on it must be dropped first;
  compaction removes its data). The primary-key column cannot be dropped.
- **DDL and running transactions:** a read-write transaction whose snapshot's catalog version
  predates an `ADD COLUMN` or `DROP COLUMN` on a table it writes fails at commit with
  `Error::SchemaChanged` and is retried by the application; a rename does not affect writes.
  This amends [ADR-0012](0012-catalog-ddl-and-manifest.md)'s "DDL never invalidates a write set".
- Column type changes are deferred.
- Stable column identity lands before any multi-run on-disk table format is frozen.

## Alternatives considered

- **Add column only:** keeps positions; a later drop would change identity over persisted data.
- **Immediate column type changes:** require table/segment rewrites and conversion-failure rules; deferred.

## Consequences

- Every persisted format stores `ColumnId`s and a schema version.

## Amendments

### 2026-11-13

A column-format run block records its slot count; a run may hold blocks of different slot
counts, and a reader returns a slot missing from a block as the column's default. NOT NULL applies to the slots a block holds.

### 2026-11-14

Accepted as specified in the the design spec, with:
runs and representation files record their slot count (`schema_columns`) as the schema
version, and the drop state lives in the catalog (`TableDef::evolution`); stored rows keep
their slot count and readers conform them to their snapshot's definition; a column a
projection or an index references cannot be dropped (`ColumnInUse`; no `DROP
PROJECTION`/`DROP INDEX` yet); compaction removes a dropped column's data once the drop is
durable and below the version horizon (no dedicated trigger); a writer whose snapshot predates
an `ADD` or `DROP` of a table it put rows into fails with `SchemaChanged` (deletes do not).

### 2026-11-26

Changes from the initial decision:

- Only indexes block a column drop (`ColumnInUse`); `drop_index` exists and projections are gone ([ADR-0030](0030-online-index-build-and-representation-drops.md) decision 7, [ADR-0035](0035-resident-projections-retired.md)).
- No column of a composite primary key can be dropped ([ADR-0025](0025-encoded-keys-and-composite-primary-keys.md) decision 3).
- WAL records are not always positional after-images: `MutationOp::Patch` logs only the changed slots ([ADR-0027](0027-partial-column-update-records.md)).

### 2026-12-11 — [ADR-0056](0056-catalog-persistence-for-sql-defaults-and-check.md)

Adds `ALTER TABLE` constraint/default catalog edits and atomic transactional table-rewrite `ALTER COLUMN TYPE`/`SET NOT NULL` preserving immutable `ColumnId`s.

### 2026-12-12 — [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md)

Stages `ALTER TABLE` column additions, drops, and renames inside `StagedCatalog` with write-set row conformance.

### 2026-12-22 — [ADR-0099](0099-id-based-catalog-dependency-graph-view-expansion.md)

Persists ID-based `(TableId, ColumnId)` view and sequence dependencies (`CATALOG_KIND_VERSION_11`) enforcing `RESTRICT`/`CASCADE` (`2BP01`) on column/table DDL.

### 2026-12-30 — [ADR-0131](0131-partial-and-expression-ordered-indexes-ir-purity.md)

Tracks all `ColumnId`s referenced in partial-index predicates and expression-index keys (`IndexDef::referenced_columns()`) for `DROP`/`ALTER COLUMN`.
