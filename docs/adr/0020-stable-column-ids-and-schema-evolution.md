# 0020. Stable column identifiers and schema evolution

- **Status:** Proposed
- **Date:** 2026-11-02
- **Phase / spec:** P1 (RFC 0001 section 8.8, question 9)
- **Related:** ADR 0004, 0012

## Context

`ColumnId` is a column's position in `TableDef.columns`. Segments, projections, indexes and
plans refer to it. Dropping a column would shift positions under persisted data, which P1
introduces.

## Decision

- `ColumnId` becomes a permanent identifier assigned at `CREATE TABLE` or `ADD COLUMN`, never
  reused; `TableDef` keeps columns with their ids and a dropped flag.
- Supported in P1, all as catalog records (metadata only): **add column** with a default (data
  written earlier reads the default; segments and runs record their schema version),
  **rename column**, **drop column** (projections and indexes on it must be dropped first;
  compaction removes its data).
- Type changes are out of P1.
- The change of identity lands before any P1 format is persisted.

## Alternatives considered

- **Add column only:** keeps positions; a later drop would change identity over persisted data.
- **Type changes in P1:** segment rewrites and conversion-failure rules; deferred.

## Consequences

- Every persisted format stores `ColumnId`s and a schema version.
