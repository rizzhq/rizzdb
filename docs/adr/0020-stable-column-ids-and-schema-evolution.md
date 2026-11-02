# 0020. Stable column identifiers and schema evolution

- **Status:** Proposed
- **Date:** 2026-11-02
- **Phase / spec:** P1 (RFC 0001 section 8.8, question 9)
- **Related:** amends ADR 0002, 0012; ADR 0004

## Context

`ColumnId` is a column's position in `TableDef.columns`. Segments, projections, indexes and
plans refer to it. Dropping a column would shift positions under persisted data, which P1
introduces.

## Decision

- `ColumnId` becomes a permanent identifier assigned at `CREATE TABLE` or `ADD COLUMN`, never
  reused. Implementation: `ColumnId` is the index into an **append-only slot list**;
  `TableDef.columns` never removes or reorders a slot, and a dropped column keeps its slot with
  a dropped flag. Rows and WAL after-images stay positional over slots (a dropped slot holds
  `Null`); every record already carries the `catalog_version` it was written at, which gives
  its schema.
- Supported in P1, all as catalog records (metadata only): **add column** with a default (data
  written earlier reads the default; segments and runs record their schema version),
  **rename column**, **drop column** (projections and indexes on it must be dropped first;
  compaction removes its data).
- **DDL and running transactions:** a read-write transaction whose snapshot's catalog version
  predates an `ADD COLUMN` or `DROP COLUMN` on a table it writes fails at commit with
  `Error::SchemaChanged` and is retried by the application; a rename does not affect writes.
  This amends ADR 0012's "DDL never invalidates a write set".
- Type changes are out of P1.
- The change of identity lands before any P1 format is persisted.

## Alternatives considered

- **Add column only:** keeps positions; a later drop would change identity over persisted data.
- **Type changes in P1:** segment rewrites and conversion-failure rules; deferred.

## Consequences

- Every persisted format stores `ColumnId`s and a schema version.
