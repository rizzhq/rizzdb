---
id: ISS-8zvs
title: "Unify autocommit DDL over transactional DDL and extract shared CommitFence for bulk_load and COPY"
status: done
priority: P1
milestone: MS-0029
depends: []
created: 2026-12-13
adrs: [ADR-0061]
closed: 2026-12-13
---

# ISS-8zvs — Unify autocommit DDL over transactional DDL and extract shared CommitFence for bulk_load and COPY

## Goal

During `MS-0028`, parallel DDL and write paths repeatedly drifted out of sync: `ddl.rs` (7
commits) vs. `txn/ddl.rs` (9 commits) diverged on pre-images, unique fences, skip-index deltas,
and post-close gating, while `bulk_load.rs` (7 commits) and `server/copy.rs` (9 commits) each
had to independently wire `CommitOutcomeUnknown`, `CloseState`, unique/FK/`CHECK` validation,
and sidecar updates.

Consolidate DDL and write-commit invariants behind single shared paths:

- Collapse autocommit engine DDL (`crates/rizzdb-txn/src/ddl.rs`) into a thin wrapper over the
  staged transactional DDL path (`crates/rizzdb-txn/src/txn/ddl.rs`, `ADR-0060`; inspired by
  `refs/duckdb/src/catalog/catalog_set.cpp`) so one DDL engine serves both autocommit and
  `BEGIN ... COMMIT/ROLLBACK`.
- Extract a shared `CommitFence` / manifest-install barrier used by both `Txn::commit` and
  `bulk_load` so `CloseState` gating, `CommitOutcomeUnknown` on ambiguous durable sync
  (`ADR-0003`, `ADR-0051`), and sidecar invalidation/updates cannot be bypassed.
- Route `COPY FROM STDIN` constraint and index checks through the same validation contract as
  `INSERT` (`refs/postgres/src/backend/commands/copyfrom.c`) without regressing `COPY`
  throughput, and record the unified boundary in an ADR.

## Behavior

1. **Shared `CommitFence` (`crates/rizzdb-txn/src/commit_fence.rs`):**
   - Mediates every durable write/DDL/manifest barrier in `rizzdb-txn`:
     - `CommitFence::enter_txn`: enforces pre-lock `close.check()`, shared `bulk_gate` +
       `CommitSection` acquisition, post-lock `poisoned` and `close.check()` (`ADR-0039`).
     - `CommitFence::enter_ddl`: drains in-flight commits (`committer_section`) and enforces
       post-lock `poisoned` and `close.check()`.
     - `CommitFence::durable_commit` / `CommitFence::durable_commit_pair`: single choke point
       for WAL append/sync, `note_durable_append`, and ambiguous-sync (`CommitOutcomeUnknown` /
       `Poisoned`) engine poisoning (`ADR-0003`, `ADR-0060`).
     - `CommitFence::enter_exclusive_manifest`: acquires exclusive `bulk_gate`, drains in-flight
       commits, re-checks `poisoned` and `close.check()` inside the exclusive gate, mediates
       `manifest.install_edit` (handling `deletions_suspended()` -> `poison()` +
       `CommitOutcomeUnknown`, `ADR-0051`), and publishes direct bulk-load state atomically
       (`visible_ts`, conflict horizon, commit stream, WAL roll).
   - Used by `Txn::commit_traced`, `Txn::commit_with_ddl`, engine DDL lifecycle helpers, and
     `Engine::bulk_load`.
2. **Unified DDL engine (`crates/rizzdb-txn/src/ddl.rs` -> `crates/rizzdb-txn/src/txn/ddl.rs`):**
   - `Txn::truncate_table` stages atomic metadata-level table truncation (`DropIndex*`,
     `DropTable`, `CreateTable`, `CreateIndex*`, `IndexReady*`) inside the transactional DDL
     engine (`ADR-0060`).
   - Synchronous autocommit DDL methods on `EngineInner` (`create_table*`, `add_column*`,
     `rename_column`, `drop_column`, `create_bitmap_index` / `create_index`, `drop_index`,
     `drop_index_with_failure`, `drop_table`, `truncate_table`) become thin wrappers over
     `EngineInner::run_autocommit_ddl`, retrying transparently on concurrent-DDL catalog-version
     conflicts (`WriteConflict`) while preserving immediate `Closed` / `Poisoned` and exact
     schema/constraint errors.
   - `ddl.rs` retains only shared lifecycle primitives (`publish_ddl`, `ddl_section`, `ddl_append`,
     sidecar removal, `reap_dropped_tables`, `unique_index_has_fk_dependent`) and the async
     online ordered-index build lifecycle (`create_ordered_index*`, `index_ready`, `index_failed`).
3. **Unified `COPY FROM STDIN` / `INSERT` row validation (`rizzdb-query` + `rizzdb-server`):**
   - `CompiledTableConstraints::finalize_insert_row` enforces `apply_type_bounds`,
     `TableDef::check_row` (`NOT NULL` / column types / arity), and `CHECK` constraints in one
     shared routine used by both SQL `INSERT` and `COPY FROM STDIN` (text and CSV).
   - `InsertFkValidator` enforces immediate vs deferred self-referential FK validation using
     `RowId`s (avoiding full-row clones in `COPY`) with memory-pool metering, shared by `INSERT`
     and `COPY FROM STDIN`.
4. **ADR:** Document the unified DDL engine, `CommitFence` durability barrier, and shared
   `COPY`/`INSERT` validation contract in a new accepted ADR.

## Tests

- `rizzdb-txn`:
  - Unit/integration tests verifying concurrent autocommit DDL retries cleanly across races,
    `Txn::truncate_table` works transactionally (commit, rollback, savepoint, indexes, FKs),
    and `CommitFence` rejects post-close / poisoned direct bulk loads and preserves
    `CommitOutcomeUnknown` on ambiguous sync.
  - Existing `transactional_ddl`, `bulk_load`, `schema_evolution`, `ordered_indexes`, and
    `recovery_v2` suites pass unchanged.
- `rizzdb-server`:
  - `COPY FROM STDIN` tests covering `NOT NULL`, `CHECK`, `DEFAULT`, type bounds, self-ref and
    external FKs, and direct bulk-load handoff under the shared validator.
- Fresh read-only agent concurrency/durability review of `commit_fence.rs`, `ddl.rs`, `txn/ddl.rs`,
  and `bulk_load.rs`.
- `scripts/check-closeout.py --pre-push` plus `loom` / crash campaign verification.

## Outcome

- **Shared `CommitFence` (`crates/rizzdb-txn/src/commit_fence.rs`):** Centralized `CloseState`
  (`ADR-0039`), poisoning, `CommitOutcomeUnknown` (`ADR-0003`, `ADR-0051`), WAL sync, and
  exclusive `bulk_gate` manifest-install / publication invariants across `Txn::commit_traced`,
  `Txn::commit_with_ddl`, engine DDL lifecycle helpers, and direct-atomic `bulk_load`.
- **Unified DDL engine (`crates/rizzdb-txn/src/ddl.rs` -> `txn/ddl.rs`):** Added
  `Txn::truncate_table` (with full savepoint rollback and recreated Ordered/Bitmap/FTS/JsonBitmap
  indexes) and collapsed synchronous autocommit DDL (`create_table*`, `add_column*`,
  `rename_column`, `drop_column`, `create_bitmap_index`/`create_index`, `drop_index`,
  `drop_index_with_failure`, `drop_table`, `truncate_table`) into thin wrappers over
  `EngineInner::run_autocommit_ddl`, removing ~1,250 lines of duplicated DDL logic while keeping
  async online ordered-index build lifecycle (`create_ordered_index*`, `index_ready`,
  `index_failed`) intact.
- **Shared `COPY FROM STDIN` / `INSERT` validation (`rizzdb-query` + `rizzdb-server`):** Added
  `CompiledTableConstraints::finalize_insert_row` and `InsertFkValidator` (immediate external FKs
  or 8-byte `RowId`-buffered self-referential deferred FKs under `QueryMemoryPool`, retiring
  full-row clones in `COPY`) and routed both SQL `INSERT` and `COPY FROM STDIN` (text + CSV)
  through them.
- **ADR & review:** Accepted `ADR-0061`. Independent concurrency/durability review caught 3 issues
  (all fixed before closeout: dropping `self.pin` before `reap_dropped_tables()` in
  `commit_with_ddl`, bounding `SnapshotTooOld` retries in `run_autocommit_ddl`, and adding
  `PoisonOnUnwind` + early `BulkFileGuard` disarming in `commit_fence.rs`/`bulk_load.rs`).
- **Verification:** `scripts/check-closeout.py --pre-push` passed 8/8 steps (1541/1541 `ci`
  nextest tests); `loom_` passed 44/44; `shuttle_` passed 6/6.


