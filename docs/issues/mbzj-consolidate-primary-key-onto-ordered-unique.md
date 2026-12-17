---
id: ISS-mbzj
title: "Consolidate primary key onto ordered unique index machinery"
status: planned
priority: P2
milestone: MS-0041
depends: []
created: 2026-12-17
---

# ISS-mbzj — Consolidate primary key onto ordered unique index machinery

## Goal

Primary keys currently use a dedicated LSM tree (`Tree::Keys`, `enc(pk) -> RowId`) and parallel code paths across `rizzdb-lsm`, `rizzdb-txn` (`TableReader`, `ConflictTable`, `WriteSet`, `bulk_load`), `rizzdb-exec` (access-path selection and storage trait), and `pg_catalog` (synthetic `_pkey` entries), duplicating the ordered `UNIQUE` index machinery (`Tree::Index`).

Consolidate primary keys onto the ordered `UNIQUE` index representation before extracting the narrowed LSM storage trait in `ISS-bxvb`:

- Represent a table's primary key as a catalog-owned ordered `UNIQUE` index (preserving PK SQL/catalog invariants: at most one PK per table, `NOT NULL` columns, non-droppable via `DROP INDEX` / `DROP COLUMN`, default `FOREIGN KEY` target, and native `_pkey` catalog metadata).
- Remove `Tree::Keys` and redundant primary-key-only storage/reader/conflict/planner methods, updating direct-run `bulk_load` and manifest/run/catalog format versions as needed (with a new or amended ADR).
- Preserve the `RowCache` fast path for point lookups and verify zero OLTP performance regression (within the `MS-0041` 10% benchmark gate) across point reads, range scans, and `bulk_load`.

