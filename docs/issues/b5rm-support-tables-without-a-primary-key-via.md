---
id: ISS-b5rm
title: "Support tables without a PRIMARY KEY via optional Tree::Keys"
status: done
priority: P1
depends: []
created: 2026-12-11
adrs: [ADR-0059, ADR-0058, ADR-0025]
closed: 2026-12-11
---

# ISS-b5rm — Support tables without a PRIMARY KEY via optional Tree::Keys

## Goal

RizzDB currently rejects `CREATE TABLE` statements and `TableDef` schemas without a `PRIMARY KEY`
(enforced in `rizzdb-sql` parser and `TableDef::validate`, and listed as a non-goal in `ADR-0058`).
However, the engine already identifies rows physically by internal monotonic 8-byte `RowId`s in
`Tree::Rows`, with `Tree::Keys` acting as a separate unique primary-key index.

When closed:
- `CREATE TABLE` without `PRIMARY KEY` (both row-primary and `WITH (storage = 'column')`, with or
  without secondary `UNIQUE`/ordered/bitmap/fulltext indexes, `CHECK`, `DEFAULT`, `FOREIGN KEY`)
  succeeds and persists across WAL replay, checkpoints, and reopen via additive
  `CATALOG_KIND_VERSION_5` (v1–v4 records remain byte-identical; manifest format unchanged with an
  empty `Tree::Keys`).
- Keyless tables skip `Tree::Keys` writes, PK uniqueness checks, `KeySpace::Primary` conflict
  entries, row-cache PK entries, and `bulk_load` PK sorting/writing (zero PK tree overhead).
- `INSERT`, `COPY`, `UPDATE`, `DELETE` (including complex/subquery `WHERE` filters without relying
  on PK), `ON CONFLICT`, `RETURNING`, `FOREIGN KEY`, `SAVEPOINT`, `ALTER TABLE`, and `pg_catalog`
  / `information_schema` reflection work cleanly on keyless tables (matching PostgreSQL/SQLite
  multiset semantics under MVCC Snapshot Isolation).
- Embedded PK-specific APIs (`get_by_key`, `key_range`, etc.) reject keyless tables cleanly with
  `Error::InvalidQuery`.
- Covered by unit, codec, WAL recovery/crash, MVCC concurrency, and SQLite differential tests,
  documented in a new ADR + `ADR-0058` / `ADR-0025` amendments + `docs/postgresql-compatibility.md`.

## Outcome

Implemented native support for tables without a `PRIMARY KEY` across the full engine stack
([ADR-0059](../adr/0059-tables-without-a-primary-key-via-optional-tree.md), amending `ADR-0025`
and `ADR-0058`):

- **`rizzdb-core`:** Permitted `0..=16` PK columns in `TableDef::validate`, added
  `TableDef::has_primary_key()`, changed `Key::of_row` / `TableDef::key_of` to return
  `Option<Key>`, rejected `Key::encode` on keyless tables with `Error::InvalidQuery`, and guarded
  `TableDef::check_index` against vacuous empty-PK matches so `UNIQUE` indexes work on keyless
  tables.
- **`rizzdb-log`:** Added additive `CATALOG_KIND_VERSION_5 = 5` (emitted only when `primary_key`
  is empty; v1–v4 records remain byte-identical) and unified `is_known_kind_version` across
  `codec.rs` and `wal.rs`. Made `OwnedPrev::key` optional and skipped PK uniqueness/change checks
  in `validate_commit_rows` and `DurableState` for keyless tables. `ManifestV2` format is unchanged
  (keyless tables keep an empty `Tree::Keys`).
- **`rizzdb-txn` & `rizzdb-model`:** Made `Prev::key`, `WriteOp::Delete`, `Prepared::keys`, and
  `ConflictTable::record` PK-optional. Keyless tables skip `Tree::Keys` memtable/run writes,
  row-cache PK entries, `KeySpace::Primary` conflicts, and `bulk_load` PK sorting/writing (0
  `Tree::Keys` runs on disk), while preserving `RowId` FCW conflict detection and secondary
  `UNIQUE` index enforcement. Embedded PK-lookup/range APIs return `Error::InvalidQuery` on
  keyless tables.
- **`rizzdb-sql` & `rizzdb-query`:** Allowed `CREATE TABLE` without `PRIMARY KEY`, updated
  `ON CONFLICT` and `FOREIGN KEY` validation/enforcement (rejecting `REFERENCES parent` without
  columns if `parent` has no PK, allowing references to `UNIQUE` indexes), added
  `row_ids_matching_keyless` via `VirtualReader` so complex expression/subquery `UPDATE`/`DELETE`
  resolve `RowId`s directly without PK lookups, and omitted synthetic `_pkey` rows in `pg_catalog`
  and `information_schema` while resolving FK index/constraint metadata against parent `UNIQUE`
  indexes.
- **Verification:** Added codec v5, engine CRUD/MVCC/bulk-load/reopen (`fast/keys.rs`), SQL
  CRUD/subquery-DML/indexes/ON CONFLICT/FK/pg_catalog/reopen (`fast/sql/keyless.rs`), and pgwire
  `COPY FROM STDIN` (`suite/pgwire_basic.rs`) tests. `scripts/check-closeout.py --fast` passed
  (1,422/1,422 `ci` nextest tests) and `scripts/check-closeout.py --differentials` passed.

