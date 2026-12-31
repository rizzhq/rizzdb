# ADR-0020 — Stable column identifiers and schema evolution

- **Status:** accepted
- **Created:** 2026-11-02
- **Amended by:** [ADR-0025](0025-encoded-keys-and-composite-primary-keys.md), [ADR-0027](0027-partial-column-update-records.md), [ADR-0030](0030-online-index-build-and-representation-drops.md), [ADR-0035](0035-resident-projections-retired.md)
- **Note:** (identity part, DDL part )
- **Audit (2026-11-26):** Amended by [ADR-0025](0025-encoded-keys-and-composite-primary-keys.md), [ADR-0027](0027-partial-column-update-records.md), [ADR-0030](0030-online-index-build-and-representation-drops.md), [ADR-0035](0035-resident-projections-retired.md). The body below is the decision as accepted; what no longer
  holds is listed in [Amendments (ADR audit, 2026-11-26)](#amendments-adr-audit-2026-11-26).
  2026-11-14)
- **Related:** amends [ADR-0002](0002-logical-only-wal.md), [ADR-0012](0012-catalog-ddl-and-manifest.md); [ADR-0004](0004-timestamps-and-identifiers.md)

## Context

`ColumnId` is a column's position in `TableDef.columns`. Segments, projections, indexes and
plans refer to it. Dropping a column would shift positions under persisted data, which P1
introduces.

## Decision

- `ColumnId` becomes a permanent identifier assigned at `CREATE TABLE` or `ADD COLUMN`, never
  reused. Implementation: `ColumnId` is the index into an **append-only slot list**;
  `TableDef.columns` never removes or reorders a slot, and a dropped column keeps its slot with
  a dropped flag. Rows and WAL after-images stay positional over slots (a dropped slot holds
  `Null`); every record carries a `catalog_version` (the latest at commit time, which equals
  the writer's snapshot version for every table it wrote, because a transaction whose
  snapshot predates a column change of such a table fails with `SchemaChanged`), which gives
  its schema. A slot index is still a position, but in a list that only grows; RFC 0001's
  "no longer the column's position" means no longer the position among *live* columns, which
  this satisfies.
- Supported in P1, all as catalog records (metadata only): **add column** with a default (data
  written earlier reads the default; segments and runs record their schema version),
  **rename column**, **drop column** (projections and indexes on it must be dropped first;
  compaction removes its data). The primary-key column cannot be dropped.
- **DDL and running transactions:** a read-write transaction whose snapshot's catalog version
  predates an `ADD COLUMN` or `DROP COLUMN` on a table it writes fails at commit with
  `Error::SchemaChanged` and is retried by the application; a rename does not affect writes.
  This amends [ADR-0012](0012-catalog-ddl-and-manifest.md)'s "DDL never invalidates a write set".
- Type changes are out of P1.
- The change of identity lands before any P1 format is persisted.

## Alternatives considered

- **Add column only:** keeps positions; a later drop would change identity over persisted data.
- **Type changes in P1:** segment rewrites and conversion-failure rules; deferred.

## Consequences

- Every persisted format stores `ColumnId`s and a schema version.

## Amendment note (2026-11-13)

A column-format run block records its slot count; a run may hold blocks of different slot
counts, and a reader returns a slot missing from a block as the column's default. NOT NULL applies to the slots a block holds.

## Amendment note (2026-11-14)

Accepted as specified in the the design spec, with:
runs and representation files record their slot count (`schema_columns`) as the schema
version, and the drop state lives in the catalog (`TableDef::evolution`); stored rows keep
their slot count and readers conform them to their snapshot's definition; a column a
projection or an index references cannot be dropped in P1 (`ColumnInUse`; no `DROP
PROJECTION`/`DROP INDEX` yet); compaction removes a dropped column's data once the drop is
durable and below the version horizon (no dedicated trigger); a writer whose snapshot predates
an `ADD` or `DROP` of a table it put rows into fails with `SchemaChanged` (deletes do not).

## Amendments (ADR audit, 2026-11-26)

Every ADR was checked against the code on `main` and against later ADRs (P2 decision log row 72).
The body above is unchanged. What it says that is no longer true:

- Only indexes block a column drop (`ColumnInUse`); `drop_index` exists and projections are gone ([ADR-0030](0030-online-index-build-and-representation-drops.md) decision 7, [ADR-0035](0035-resident-projections-retired.md)).
- No column of a composite primary key can be dropped ([ADR-0025](0025-encoded-keys-and-composite-primary-keys.md) decision 3).
- WAL records are not always positional after-images: `MutationOp::Patch` logs only the changed slots ([ADR-0027](0027-partial-column-update-records.md)).
