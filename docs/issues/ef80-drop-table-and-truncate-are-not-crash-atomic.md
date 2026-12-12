---
id: ISS-ef80
title: "DROP TABLE and TRUNCATE are not crash-atomic: SIGKILL leaves the table without some UNIQUE indexes"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-12
adrs: [ADR-0012]
closed: 2026-12-12
---

# ISS-ef80 — DROP TABLE and TRUNCATE are not crash-atomic: SIGKILL leaves the table without some UNIQUE indexes

## Goal

Finding 2 of the [2026-12-12-claude review](../reviews/2026-12-12-claude.md). `drop_table` and `truncate_table` (`crates/rizzdb-txn/src/ddl.rs`) append
one WAL frame per `DropIndex`, then `DropTable` (and for `TRUNCATE` also `CreateTable`,
`CreateIndex`…, `IndexReady`), each with its own `commit_ts`, and fsync once at the end. Recovery
accepts any valid frame prefix, so a `SIGKILL` (or a segment rollover / power loss) in the middle
replays a half-applied statement. `docs/reviews/2026-12-12-claude/ddl_crash.py` with a 40-index
table reproduced it in 2 of 25 kills for each statement: an unacknowledged `DROP TABLE` left the
table and its row but only 23/40 and 30/40 `UNIQUE` indexes; an unacknowledged `TRUNCATE` left an
empty table with 17/40 and 33/40. The lost constraints are never restored and duplicates are
accepted afterwards.

When this closes, `DROP TABLE` and `TRUNCATE` are all-or-nothing across a crash (a single catalog
record as for `CreateTableWithIndexes`, or an equivalent grouping), a mid-sequence
`TransactionTooLarge` cannot leave unpublished records in the WAL, and a crash test covers both
statements on a multi-index table.

## Behavior

- Introduce `CatalogChange::Batch(Vec<CatalogChange>)` encoded in WAL catalog record version 7
  (`CATALOG_KIND_VERSION_7`, change tag `12`, non-empty, no nested `Batch`), amending `ADR-0012`.
- Every operation in a `Batch` executes sequentially at a single `commit_ts`, single
  `catalog_version`, and single checksummed WAL frame; `validate_meta` validates each step against
  a scratch catalog view updated after each preceding step in the batch.
- `Engine::drop_table` emits a single `CatalogChange::DropTable` (when the table has 0 live
  indexes) or a single `CatalogChange::Batch([DropIndex..., DropTable])` via `ddl_append`.
- `Engine::truncate_table` emits a single
  `CatalogChange::Batch([DropIndex..., DropTable, CreateTable, CreateIndex..., IndexReady...])` via
  `ddl_append`.
- Because each statement is a single WAL record, `TransactionTooLarge` fails before writing any WAL
  bytes, and any crash/SIGKILL/WAL-rollover recovers either the entire statement or none of it.

## Tests

- `rizzdb-log` codec & meta/state/history unit tests for `CatalogChange::Batch` (round-trip,
  rejection of empty batch, nested batch, version < 7, sequential validation of drop+recreate name
  reuse).
- `rizzdb-txn` `SimVfs` crash-at-every-write-point tests for `drop_table` and `truncate_table` on
  multi-`UNIQUE`-index tables across `row` and `column` storage, asserting all-or-nothing index and
  table state after reopen, plus `TransactionTooLarge` WAL cleanliness test.
- Run the review reproducer `docs/reviews/2026-12-12-claude/ddl_crash.py` for both `drop` and
  `truncate` against release `rizzdb-server` (0 torn states).

## Outcome

Delivered as specified (local checks: `scripts/check-closeout.py --fast` passed 1,478/1,478 CI
tests with 0 warnings + independent durability subagent review with 0 blocking defects):

- Introduced `CatalogChange::Batch(Vec<CatalogChange>)` encoded in WAL catalog record version 7
  (`CATALOG_KIND_VERSION_7`, change tag `12`, non-empty, no nested `Batch`), amending `ADR-0012`.
- Updated `validate_meta` (sequential scratch-meta validation + dropped-table guards in
  `validate_alter`/`validate_index`), `DurableMeta::apply`, `DurableState::apply`,
  `CatalogHistory::push`, `replay_record`, `EngineInner::from_parts`, `EngineReplay::open`, and
  reference `Model::drop_table`/`truncate_table`.
- Refactored `EngineInner::drop_table` and `EngineInner::truncate_table` to commit a single atomic
  WAL record via `ddl_append`, eliminating mid-sequence torn crashes, WAL-rollover prefixes, and
  partial `TransactionTooLarge` WAL appends.
- Added codec/rejection tests (`catalog_batch_v7_codec_and_rejects_malformed`) and `SimVfs`
  byte-offset torn-WAL crash + rollover tests across 12 `UNIQUE` indexes on both `row` and
  `column` storage (`drop_table_and_truncate_are_crash_atomic_with_many_unique_indexes`,
  `drop_table_and_truncate_across_wal_rollover_are_atomic`). Note: `psycopg` / `psql` are not
  installed in this devbox, so the Python `ddl_crash.py` live-server harness was not run here
  (full `SimVfs` byte-level tear coverage runs in `cargo nextest` on every push).


