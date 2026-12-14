---
id: ISS-k7nq
title: "Extract generic SidecarIndexStore lifecycle unifying FtsStore and JsonBitmapStore"
status: done
priority: P1
milestone: MS-0029
depends: []
created: 2026-12-13
adrs: [ADR-0063]
closed: 2026-12-14
---

# ISS-k7nq — Extract generic SidecarIndexStore lifecycle unifying FtsStore and JsonBitmapStore

## Goal

`crates/rizzdb-txn/src/fts.rs` (2,302 LOC, 6 commits in `MS-0028`) and
`crates/rizzdb-txn/src/json_bitmap.rs` (1,578 LOC, 7 commits in `MS-0028`) hand-duplicate the
same delicate concurrency state machine: `persist_lock` + atomic `apply_commit` against torn
reads, budgeted `build_buffer` during online `CREATE INDEX`, `persist_buffer` + rebase +
overflow fallback during streaming disk persistence, `scan_fallback` on memory budget exhaustion
or corruption, and `CloseState`/checkpoint/transactional-DDL coordination. Mirror-image P0 bugs
repeatedly surfaced in both stores across Rounds 1–15.

Extract a single generic `SidecarIndexStore<I: SidecarIndex>` lifecycle state machine
(`Building -> Live -> Persisting -> Fallback -> Closed`):

- Centralize locking, atomic `apply_commit`, budgeted `build_buffer`/`persist_buffer` with rebase
  and overflow handling, `scan_fallback`, `checkpoint_volume_due` accounting, and
  `CloseState`/DDL hooks in one module (inspired by
  `refs/duckdb/src/storage/table/table_index_list.cpp` and
  `refs/tantivy/src/indexer/segment_updater.rs`).
- Migrate both `FtsStore` and `JsonBitmapStore` to implement the narrow `SidecarIndex` trait
  (domain apply, streaming write, byte estimation, query).
- Verify the generic state machine with `loom`/`shuttle` concurrency models and document the
  contract (plus the trade-off vs. per-run ClickHouse-style
  `refs/clickhouse/src/Storages/MergeTree/MergeTreeIndices.h` indexes) in an ADR.

## Behavior

1. **Generic sidecar lifecycle (`crates/rizzdb-txn/src/sidecar.rs`):**
   - Defines narrow `SidecarIndex` trait for domain-specific index mutations, scratch reuse,
     streaming persistence, byte estimation, and optional lazy disk reopen.
   - Defines explicit `SidecarPhase<Op>` state machine (`Building -> Live -> Persisting ->
     Fallback -> Closed`) inside `SidecarState<I>`, eliminating contradictory flag/buffer
     combinations by construction.
   - Defines `LiveSidecar<I>` and `SidecarIndexStore<I>` centralizing:
     - `by_index` / `by_table` registry + lock-free `count` fast path.
     - Atomic per-index `apply_commit` (single `write(&live.inner)` acquisition per touched index
       so concurrent `persist_one` never observes a torn half-applied commit).
     - Budgeted `Building` commit buffer with overflow transition to `Fallback`, plus
       `finish_build` / `fail_build` catch-up & drop-race safety.
     - `persist_lock`-serialized `persist_one` with `PersistGuard` unwind/error recovery (never
       resurrecting `Fallback` or `Closed`), `Persisting` rebase buffer + overflow handling,
       WAL-durability barrier before disk write, atomic `.tmp` + `rename` + `sync_dir`, drop-race
       cleanup, and optional lazy disk-backed reopen.
     - `persist_dirty`, `remove_index` (transitions to `Closed` + clears memory + removes files),
       `memory_bytes`, `cached_memory_bytes`, `has_dirty`, `checkpoint_volume_due`, and
       `sweep_orphan_sidecars`.
2. **Migration of `FtsStore` and `JsonBitmapStore`:**
   - `FtsIndex` and `JsonBitmapIndex` implement `SidecarIndex`.
   - `LiveFts = LiveSidecar<FtsIndex>`, `FtsStore = SidecarIndexStore<FtsIndex>`.
   - `LiveJsonBitmap = LiveSidecar<JsonBitmapIndex>`, `JsonBitmapStore = SidecarIndexStore<JsonBitmapIndex>`.
   - `storage.rs::checkpoint_volume_due` uses `SidecarIndexStore::checkpoint_volume_due`.
3. **ADR (`ADR-0063`):**
   - Documents the `SidecarIndexStore` lifecycle contract, lock ordering, durability & crash
     recovery invariants, and the architectural trade-off vs. per-run ClickHouse-style secondary
     indexes.

## Tests

- `rizzdb-txn`:
  - Unit tests in `sidecar::tests` covering every phase transition (`Building -> Live`,
    `Building -> Fallback` on buffer overflow and build error, `Live -> Persisting -> Live` with
    rebase and without rebase, `Persisting -> Fallback` on overflow + resident cap,
    `Persisting -> Live` on VFS error without resurrecting `Fallback`/`Closed`, and `-> Closed`).
  - `loom` exhaustive concurrency models in `sidecar::loom_tests` (`loom_sidecar_persist_rebase_never_loses_commit`,
    `loom_sidecar_build_replay_never_loses_commit`, `loom_sidecar_drop_during_persist_leaves_no_orphan_or_resurrection`,
    plus `_must_fail` mutation checks).
  - `shuttle` deterministic concurrency test in `shuttle_tests.rs` (`shuttle_sidecar_fts_and_jbm_concurrent_commits_persist_and_drop`)
    running `EngineInner` + `SimVfs` with concurrent `INSERT`/`UPDATE`/`DELETE`, `checkpoint()`,
    and `CREATE`/`DROP` sidecar indexes.
- Fresh read-only concurrency/durability review (`research` subagent) over `sidecar.rs`, `fts.rs`,
  and `json_bitmap.rs`.
- Full `scripts/check-closeout.py --pre-push`, `loom_`, and `shuttle_` runs.

## Outcome

- Extracted generic `SidecarIndexStore<I: SidecarIndex>`, `LiveSidecar<I>`, `SidecarState<I>`, `SidecarBudget`, `sweep_orphan_sidecars`, and explicit mutually-exclusive `SidecarPhase<Op>` (`Building -> Live -> Persisting -> Fallback -> Closed`) in `crates/rizzdb-txn/src/sidecar.rs`.
- Migrated `FtsStore`/`LiveFts` (`crates/rizzdb-txn/src/fts.rs`) and `JsonBitmapStore`/`LiveJsonBitmap` (`crates/rizzdb-txn/src/json_bitmap.rs`) to implement `SidecarIndex` and alias `SidecarIndexStore` / `LiveSidecar`, removing >1,000 lines of duplicated concurrency and persistence logic.
- Authored accepted `ADR-0063` (`docs/adr/0063-generic-sidecarindexstore-lifecycle-for-engine.md`) documenting the lifecycle state machine, lock order, durability contract, and trade-off vs. per-run ClickHouse-style secondary indexes.
- Completed a fresh read-only concurrency/durability review and fixed all 6 findings: concurrent `remove_index` vs `persist_one` `.tmp`/`rename`/`sync_dir` cleanup, `persistable` gating + exponential backoff in `checkpoint_volume_due`/`checkpoint_step_inner`, monotonic `cached_bytes` hints + post-build/rebase resident cap enforcement, skipping `commit_ts <= min_covered_ts` in `Building`, guarding `shut_down` sidecar persist on poison/seal failures, and loading sidecars before spawning background tasks on `Engine::open`.
- Verified with `loom_` (50/50 passed, including 6 new sidecar models + `_must_fail` mutation checks), `shuttle_` (7/7 passed, including `shuttle_sidecar_fts_and_jbm_concurrent_commits_persist_and_drop`), and `scripts/check-closeout.py --pre-push` (8/8 passed, 1560/1560 tests).
