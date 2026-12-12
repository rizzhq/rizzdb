---
id: ISS-xymt
title: "Publish CREATE TABLE and its unique indexes atomically"
status: done
priority: P0
milestone: MS-0026
depends: []
split-from: ISS-z1w5
created: 2026-12-11
adrs: [ADR-0056]
closed: 2026-12-12
---

# ISS-xymt — Publish CREATE TABLE and its unique indexes atomically

## Goal

Make CREATE TABLE with UNIQUE constraints atomic for readers, writers and recovery.
In [Astra's review](../reviews/2026-12-11-astra.md#schema-changes), reusing an existing
constraint index name returns 42P07 after the new table has been published. A retry with
IF NOT EXISTS succeeds and duplicate keys can be stored.

A failed statement must leave neither a visible table nor stray indexes. Test collisions
on the first and later unique indexes, concurrent observation during publication, failure
injection and reopen on both layouts. Every visible successful creation must enforce all
declared constraints from its first write.

## Behavior

- **Single-frame atomic catalog record (`ADR-0056` amendment, `crates/rizzdb-log`):**
  - Add `CatalogChange::CreateTableWithIndexes { table: TableDef, indexes: Vec<IndexDef> }`
    (change tag `11`) encoded under additive `CATALOG_KIND_VERSION_6 = 6` in `codec.rs` (tables
    without inline unique indexes continue writing `CatalogChange::CreateTable` `v1`–`v5`
    byte-identically).
  - `validate_meta` validates the table definition, non-empty `indexes`, contiguous `IndexId`s
    starting at `view.indexes().len()`, ordered index rules against `table`, and index-name
    uniqueness against both live indexes and earlier entries in the same record.
  - `DurableMeta::apply` and `DurableState::apply` register the table, register every attached
    index at `commit_ts`, and mark every ordered index `index_ready` at `commit_ts`.
  - `CatalogHistory` records the table version at `commit_ts`; recovery (`recovery.rs`) creates
    the table authority and attaches every ordered index before replaying later commits;
    `Engine::open` (`open.rs`) populates `CatalogEntry`, `IndexEntry`s, and `Lifecycle::IndexReady`
    entries at the single `(commit_ts, catalog_version)` so `start_index_builds()` marks them
    complete immediately.
- **Atomic engine DDL publication (`crates/rizzdb-txn/src/ddl.rs`):**
  - Add `Engine::create_table_with_unique_indexes` which inside a single drained
    `committer_section`:
    - Checks table-name existence first (honoring `if_not_exists` ONLY when the table itself
      already exists, never swallowing an index-name collision on a new table).
    - Validates `TableDef`, external and self-referencing foreign keys, storage configuration, and
      every unique index definition and name before touching the WAL.
    - Emits a single `CreateTable` (when `unique_indexes` is empty) or `CreateTableWithIndexes`
      (when non-empty) WAL frame with one fsync.
    - Builds the table authority, attaches every unique index (`index_added`, `index_backfilled`,
      `set_index_complete`), and publishes table + indexes + `IndexReady` in a single `catalog.swap`.
- **SQL `CREATE TABLE` (`crates/rizzdb-query/src/sql/mod.rs`):**
  - Replace the two-step `create_table_with_options` + per-unique-index loop with a single call to
    `engine.create_table_with_unique_indexes(...)` (handling `if_not_exists` cleanly so an index
    name collision on a new table always returns `42P07` even with `IF NOT EXISTS`).

## Tests

- `crates/rizzdb-log/src/codec.rs`: unit test verifying `CATALOG_KIND_VERSION_6` round-trip for
  `CatalogChange::CreateTableWithIndexes` (including keyed, keyless, `CHECK`, `DEFAULT`, `FK`,
  and multiple unique indexes) and rejection of empty/malformed index lists.
- `crates/rizzdb-txn/tests/fast/keys.rs`:
  - `create_table_with_unique_indexes_is_atomic_on_collision_failure_and_reopen`: tests collision
    on first and second unique index names, WAL append/sync failure injection via `SimVfs` +
    reopen (neither partial table nor stray index survives), concurrent reader/writer threads
    observing publication (every snapshot seeing the table immediately sees all unique indexes
    ready and enforces uniqueness on its first write), and clean reopen across both `Lsm` and
    `Column` storage.
- `crates/rizzdb-query/tests/fast/sql/ddl_dml.rs`:
  - `create_table_unique_collision_is_atomic_with_and_without_if_not_exists`: reproduces Astra's
    exact scenario (collision on 1st and 2nd `UNIQUE` constraint name, retry with `IF NOT EXISTS`,
    verify table does not exist and cannot store duplicates, verify clean creation including
    keyless `UNIQUE` tables + duplicate rejection + reopen on both `Lsm` and `Column` storage).

## Outcome

- Added `CatalogChange::CreateTableWithIndexes { table, indexes }` (tag `11`) under additive
  `CATALOG_KIND_VERSION_6 = 6` (`ADR-0056` amendment) across `crates/rizzdb-log` (`record.rs`,
  `codec.rs`, `meta.rs`, `state.rs`, `history.rs`, `recovery.rs`) and `crates/rizzdb-txn`
  (`open.rs`, `ddl.rs`), keeping v1–v5 WAL records byte-identical for tables without inline unique
  indexes.
- Added `Engine::create_table_with_unique_indexes` and updated SQL `CREATE TABLE` in
  `crates/rizzdb-query/src/sql/mod.rs` to validate all unique index names (including preserving
  explicit `CONSTRAINT` names verbatim) and publish table + ready unique indexes atomically in one
  WAL frame and one `catalog.swap`, with `IF NOT EXISTS` applying strictly to table existence.
- Independent WAL & DDL atomicity review verified codec/recovery/checkpoint/concurrency safety
  and caught a stale unknown-version test (`CATALOG_KIND_VERSION_5 + 1` in `wal.rs`), plus minor
  post-WAL `PoisonOnUnwind` ordering and test-coverage improvements — all fixed.
- Verified with `scripts/check-closeout.py --fast` (`1,437/1,437` `ci` nextest passed).


