# ADR-0061 — Unified DDL engine, CommitFence, and COPY/INSERT validation

- **Status:** accepted
- **Created:** 2026-12-13
- **Amends:** [ADR-0003](0003-single-commit-sequencer.md), [ADR-0012](0012-catalog-ddl-and-manifest.md), [ADR-0023](0023-group-commit-and-watermarks.md), [ADR-0030](0030-online-index-build-and-representation-drops.md), [ADR-0039](0039-owned-sessions-and-engine-close.md), [ADR-0051](0051-direct-run-bulk-load-and-executor-based-parallel.md), [ADR-0056](0056-catalog-persistence-for-sql-defaults-and-check.md), [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md)
- **Amended by:** [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md), [ADR-0097](0097-unified-sqlsession-state-machine-in-rizzdb-query.md), [ADR-0109](0109-transactional-guc-stack-unified-constraints-and.md)

## Context

Autocommit DDL (`crates/rizzdb-txn/src/ddl.rs`) and transactional DDL (`crates/rizzdb-txn/src/txn/ddl.rs`, [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md)) evolved as parallel implementations, repeatedly drifting on pre-images, unique-index build fences, FK dependency guards, sidecar cleanup, and post-close gating. Similarly, `Txn::commit`, DDL commits, and direct-atomic `bulk_load` ([ADR-0051](0051-direct-run-bulk-load-and-executor-based-parallel.md)) each implemented their own `CloseState`, poisoning, `bulk_gate`, and `CommitOutcomeUnknown` ([ADR-0003](0003-single-commit-sequencer.md)) checks, and `COPY FROM STDIN` (`crates/rizzdb-server/src/copy.rs`) maintained its own row-validation and deferred-FK logic separate from SQL `INSERT`.

## Decision

1. **Single synchronous DDL engine:** All synchronous autocommit DDL on `EngineInner` (`create_table*`, `add_column*`, `rename_column`, `drop_column`, `create_bitmap_index` / `create_index`, `drop_index`, `drop_index_with_failure`, `drop_table`, and `truncate_table`) executes through `EngineInner::run_autocommit_ddl`, which wraps the staged transactional DDL engine (`Txn` in `txn/ddl.rs`) and retries transparently on concurrent-DDL catalog-version conflicts (`WriteConflict`) or transient snapshot-age races (`SnapshotTooOld`). `Txn::truncate_table` stages atomic metadata-level table truncation inside the same transactional overlay and savepoint undo log. `ddl.rs` retains only shared lifecycle helpers and the asynchronous online ordered-index build lifecycle (`create_ordered_index*`, `index_ready`, `index_failed`).
2. **Shared `CommitFence` barrier (`crates/rizzdb-txn/src/commit_fence.rs`):** Every durable commit, DDL, and direct manifest-install path enters through `CommitFence`:
   - `CommitFence::enter_txn` and `CommitFence::enter_ddl` enforce the `CloseState` ([ADR-0039](0039-owned-sessions-and-engine-close.md)) and `poisoned` checks inside the commit lock before timestamp assignment.
   - `CommitFence::durable_commit` and `CommitFence::durable_commit_pair` centralize WAL sync, watermark advancement, and `CommitOutcomeUnknown` / `Poisoned` engine poisoning ([ADR-0003](0003-single-commit-sequencer.md), [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md)).
   - `CommitFence::enter_exclusive_manifest` holds `bulk_gate` exclusively (rank 4), drains in-flight commits (rank 5), verifies `!poisoned` and `!closed`, mediates `manifest.install_edit` (rank 6) with ambiguous-sync poisoning ([ADR-0051](0051-direct-run-bulk-load-and-executor-based-parallel.md)), and publishes direct bulk-load state atomically under `CommitSection`.
3. **Shared `COPY FROM STDIN` / `INSERT` validation (`rizzdb-query`):** Both SQL `INSERT` and `COPY FROM STDIN` (text and CSV) finalize every row through `CompiledTableConstraints::finalize_insert_row` (type bounds, `NOT NULL`/column types, and `CHECK` constraints) and enforce foreign keys through `InsertFkValidator` (immediate external FK checks or `RowId`-buffered self-referential deferred checks under `QueryMemoryPool`, avoiding full-row clones).

## Alternatives considered

- **Keep autocommit DDL directly inside `CommitSection` and share helper functions:** Still leaves two distinct WAL-record assembly, catalog-swap, sidecar-cleanup, and post-commit wake paths that can diverge whenever a new index kind or constraint is added.
- **Route online async `create_ordered_index` through `Txn::commit_with_ddl`:** Rejected because `Txn::commit_with_ddl` waits synchronously for ordered-index builds, whereas `Engine::create_ordered_index` is explicitly asynchronous and returns at `T0` while maintenance backfills in the background ([ADR-0030](0030-online-index-build-and-representation-drops.md)).

## Consequences

- Any new DDL invariant (FK guard, unique fence, sidecar teardown, or constraint check) is implemented once in `txn/ddl.rs` and applies identically to autocommit and `BEGIN ... COMMIT/ROLLBACK` callers.
- `TRUNCATE TABLE` is now also available transactionally (`Txn::truncate_table`) with full savepoint rollback.
- Direct-atomic `bulk_load`, `Txn::commit`, and DDL share one auditable lock-rank and `CommitOutcomeUnknown` implementation (`commit_fence.rs`).
- `COPY FROM STDIN` cannot drift from `INSERT` on `CHECK`, `NOT NULL`, type bounds, or foreign keys, and uses `O(8 bytes/row)` `RowId` tracking instead of cloning rows for self-referential FKs.

## Amendments

### 2026-12-15 — [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md)

Extends `CommitFence::enter_exclusive_manifest` to drain queued chunked commits and respect active `KIND_TXN_CHUNK` `WalHold`s.

### 2026-12-22 — [ADR-0097](0097-unified-sqlsession-state-machine-in-rizzdb-query.md)

Narrows `COPY` catalog-stability checks to target-table-scoped `Catalog::table_schema_unchanged_since`.

### 2026-12-23 — [ADR-0109](0109-transactional-guc-stack-unified-constraints-and.md)

Consolidates runtime `FOREIGN KEY` checks across SQL DML and `COPY FROM STDIN` onto `rizzdb_exec::check_row_foreign_keys`.
