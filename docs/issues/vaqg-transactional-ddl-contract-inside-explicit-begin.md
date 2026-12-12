---
id: ISS-vaqg
title: "Transactional DDL contract inside explicit BEGIN ... ROLLBACK blocks"
status: done
priority: P1
milestone: MS-0028
depends: [ISS-ef80]
created: 2026-12-12
adrs: [ADR-0060]
closed: 2026-12-12
---

# ISS-vaqg — Transactional DDL contract inside explicit BEGIN ... ROLLBACK blocks

## Goal

Finding 9 of the [2026-12-12-claude review](../reviews/2026-12-12-claude.md). Today,
`BEGIN; DROP TABLE tx; ROLLBACK;` executes `DROP TABLE` immediately via auto-commit (because the
explicit transaction has no buffered DML writes yet) and then answers `ROLLBACK` with success while
`tx` is permanently gone. Meanwhile ORM migration tools (`sqlx`, Alembic, Drizzle) wrap
`CREATE TABLE` migrations inside `BEGIN ... COMMIT`.

Eliminate silent non-rollbackable destructive DDL inside explicit transactions by designing and
implementing a sound transactional DDL contract (either full transactional DDL over staged catalog
batches + atomic WAL commit, or safe rejection policy agreed with the user), documented in an ADR
and verified across `pgwire`, embedded `Connection`, `ROLLBACK`, `SAVEPOINT`, and ORM suites.

## Outcome

Implemented True Transactional DDL end-to-end (`ADR-0060`):

- **Atomic mixed DDL+DML WAL framing (`rizzdb-log`):** Added `KIND_CATALOG_AND_COMMIT = 3` (`WalFrame::Pair`, `WalWriter::append_pair`, `Durable::commit_pair`) framing `(CatalogRecord at T, CommitRecord at T+1)` inside a single CRC32C-protected WAL frame so a crash or torn write recovers either both DDL and DML or neither, with segment rollover naming on `first_ts` and accurate `WalReader::count_remaining_frames` accounting.
- **Transaction-private staged catalog overlay & savepoint undo (`rizzdb-txn`):** Added `StagedCatalog`, `DdlUndoMark`, and `Txn::{create_table_with_unique_indexes, create_index_def, drop_index, drop_table, add_column, rename_column, drop_column}` with full `SAVEPOINT` / `ROLLBACK TO SAVEPOINT` / `ROLLBACK` support, buffered DML conformance on `ALTER TABLE ADD/DROP COLUMN` and `DROP TABLE`, synchronous uniqueness validation for staged `CREATE UNIQUE INDEX`, and FCW catalog/DML conflict detection (`WriteConflict` / `SchemaChanged` -> `40001`). Routed all `Txn` read/write/stream/index paths (`txn/read.rs`, `txn/write.rs`, `batch_stream.rs`, `ordered.rs`, `facets.rs`, `fts.rs`, `json_bitmap.rs`, `index/read.rs`) through `catalog_view()` and `effective_catalog_version()`.
- **SQL, embedded `Connection`, and `pgwire` (`rizzdb-query`, `rizzdb`, `rizzdb-server`):** Implemented all 5 catalog DDL statements inside `exec_stmt_in_txn` (with statement savepoints and FK resolution against `&Txn`), removed the auto-commit DDL bypass in `protocol.rs`, bypassed prepared-statement `cached_desc` when staged DDL is active, and mapped `Error::SchemaChanged` to `40001`.
- **Independent concurrency/durability review & verification:** An independent fresh-agent review identified 5 P0 and 6 P1 edge cases (`BatchStream` catalog view, mixed DDL+DML sync/FTS/JSON-bitmap index apply, truncating future concurrent DDL entries in `StagedCatalog`, ADR-0030 `index_complete` FCW check, `staged_unique_building` fencing & build cleanup, FTS/JSON-bitmap/ordered staged index aliasing, `cached_desc` poisoning, `count_remaining_frames` for pair frames, drop cleanup, and internal-savepoint atomicity on `TransactionTooLarge`) — all fixed structurally before commit. Verified with 1,500/1,500 `--pre-push` tests (including byte-level `SimVfs` torn-frame crash atomicity across `Lsm` and `Column`, mixed-index updates, `pgwire` explicit & implicit multi-statement/pipeline suites, and embedded `Connection` tests) and clean `cargo doc --workspace --no-deps`.

Friction / suggestions: none.

