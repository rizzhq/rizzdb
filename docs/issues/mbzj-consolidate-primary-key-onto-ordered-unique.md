---
id: ISS-mbzj
title: "Consolidate primary key onto ordered unique index machinery"
status: done
priority: P2
milestone: MS-0041
depends: []
created: 2026-12-17
adrs: [ADR-0090, ADR-0014, ADR-0029, ADR-0053, ADR-0059]
closed: 2026-12-18
---

# ISS-mbzj — Consolidate primary key onto ordered unique index machinery

## Goal

Primary keys currently use a dedicated LSM tree (`Tree::Keys`, `enc(pk) -> RowId`) and parallel code paths across `rizzdb-lsm`, `rizzdb-txn` (`TableReader`, `ConflictTable`, `WriteSet`, `bulk_load`), `rizzdb-exec` (access-path selection and storage trait), and `pg_catalog` (synthetic `_pkey` entries), duplicating the ordered `UNIQUE` index machinery (`Tree::Index`).

Consolidate primary keys onto the ordered `UNIQUE` index representation before extracting the narrowed LSM storage trait in `ISS-bxvb`:

- Represent a table's primary key as a catalog-owned ordered `UNIQUE` index (preserving PK SQL/catalog invariants: at most one PK per table, `NOT NULL` columns, non-droppable via `DROP INDEX` / `DROP COLUMN`, default `FOREIGN KEY` target, and native `_pkey` catalog metadata).
- Remove `Tree::Keys` and redundant primary-key-only storage/reader/conflict/planner methods, updating direct-run `bulk_load` and manifest/run/catalog format versions as needed (with a new or amended ADR).
- Preserve the `RowCache` fast path for point lookups and verify zero OLTP performance regression (within the `MS-0041` 10% benchmark gate) across point reads, range scans, and `bulk_load`.

## Outcome

Consolidated primary keys onto the catalog-owned ordered `UNIQUE` index machinery (`ADR-0090`, amending `ADR-0014`, `ADR-0029`, `ADR-0053`, and `ADR-0059`, and updating `docs/architecture.md`):

- **Schema & catalog:** Added `TableDef::primary_key_index: Option<IndexId>` and `IndexDef::is_primary_key_of`. Every keyed table atomically creates a catalog-owned `<table_name>_pkey` ordered `UNIQUE` index (disambiguated on collision), blocks standalone `DROP INDEX` / PK `DROP COLUMN`, cleans up on `DROP TABLE` / `TRUNCATE TABLE`, and surfaces native `pg_catalog` / `information_schema` metadata without synthetic PK index OIDs.
- **LSM & log formats:** Removed `Tree::Keys` from `rizzdb-lsm` and `rizzdb-log`, bumped on-disk format versions (`MANIFEST_V10_MAGIC`, WAL segment v9, WAL payload v8, LSM run v4) and refreshed `fuzz/corpus/`. Added prefix-Bloom hashing, `prefix_probe`, and parallel batched `multi_prefix_probe` (`read_many` / `read_many_files`) for `Tree::Index`, preserving the `RowCache` fast path on PK point reads and direct-run `COPY` bulk load (`BulkKeySorter` writing `Tree::Index(pk_id)` runs).
- **Transaction, planner & execution:** Unified `ConflictTable` onto `IndexId` keys, removed parallel PK-only scan/extreme/limit paths from `rizzdb-exec` (`Storage`, `access.rs`, `explain.rs`, `select.rs`, `aggregate.rs`) and `rizzdb-query` (`Reader`, `pg_catalog.rs`, `facets/sort_rows.rs`), and added a unified streaming ordered-index chunk cursor (`Txn::index_range_chunk_columns` / `OrderedOrder`) with adaptive byte-capped batching and spilled write-set overlay (`ADR-0067`, `ADR-0081`).
- **Verification:** Independent diff review completed (5 findings fixed, including spilled write-set overlay in `ordered.rs`, `missing_index_row` error surfacing, and `pg_catalog` disambiguated PK constraint names); full 14-step `scripts/check-closeout.py --pre-push` (including `loom`, `shuttle`, `1550` CI tests, `rizzdb-bench`, and compat smoke) and all `313` release differential oracles (`scripts/check-closeout.py --differentials`, including parallel `read_many` cold lookup speedup) passed.

