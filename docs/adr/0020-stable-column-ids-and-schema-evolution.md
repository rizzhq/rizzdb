# ADR-0020 — Stable column identifiers and schema evolution

- **Status:** accepted
- **Created:** 2026-11-02
- **Related:** [ADR-0002](0002-logical-only-wal.md), [ADR-0035](0035-resident-projections-retired.md), [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md)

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
  This refines the baseline rule in [MVCC & Transactions](../internals/mvcc-and-transactions.md) that DDL never invalidates a write set.
- Column type changes are deferred.
- Stable column identity lands before any multi-run on-disk table format is frozen.

## Alternatives considered

- **Add column only:** keeps positions; a later drop would change identity over persisted data.
- **Immediate column type changes:** require table/segment rewrites and conversion-failure rules; deferred.

## Consequences

- Every persisted format stores `ColumnId`s and a schema version.

*Current specification:* [SQL & Type System](../internals/sql-and-types.md).
