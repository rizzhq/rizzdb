---
id: ISS-tcst
title: "Fix live CI/Nightly failures and eliminate fast-tier test flakiness"
status: done
priority: P0
milestone: MS-0018
depends: []
created: 2026-12-08
closed: 2026-12-08
---

# ISS-tcst — Fix live CI/Nightly failures and eliminate fast-tier test flakiness

## Goal

Two live CI/Nightly failures and three recurring flaky tests currently undermine confidence in
`main` and block automatic demo deploys:

1. **Nightly deterministic failure (run `48072763255`):**
   `rizzdb-bench::experiments::drop_column_completes_at_small_scale` panics at
   `crates/rizzdb-bench/tests/experiments.rs:459` across all three matrix jobs (`full`, `lsm-tiny`,
   and `storage-column`).
2. **CI fast-tier timeout (run `48119108190`):**
   `rizzdb::bulk_load::bulk_load_row_and_column_reopen_wal_replay_and_indexes` exceeded the 15 s
   `--profile ci` `slow-timeout` guardrail (`15.008s`), failing CI and skipping `Deploy demo`.
3. **Three known flakes logged in `docs/suggestions.md`:**
   - `process_kill_keeps_acknowledged_commits` fails under full parallel nextest CPU load (0
     recoveries loaded persisted representations across 20 10–150 ms kill delays; passes on rerun
     with the same seed `2454167516836694479`).
   - `json_path_operators_typed_extractors_cast_and_expr_group_by` asserts `OrderedIndex idx_cat`
     without waiting for async `CREATE INDEX` readiness (`wait_index_ready`).
   - `rizzdb-lsm::tree::deep_trees_read_equal_the_model_and_settle` failed release differentials
     once with `depth >= 3` in 14/32 proptest cases and passed on rerun.

When this issue closes:
- `drop_column_completes_at_small_scale` is diagnosed and fixed (or its expectation updated if
  genuinely superseded by recent compression/encoding changes, after verifying no engine bug) and
  passes under default, `RIZZDB_LSM_TINY=1`, and `RIZZDB_STORAGE=column`.
- `bulk_load_row_and_column_reopen_wal_replay_and_indexes` runs comfortably under the 5 s warning
  threshold in `--profile ci` (or its heavy sub-cases are split to `slow_` while keeping fast-tier
  coverage intact).
- All three flakes are eliminated (`wait_index_ready`, robust checkpoint/threads-required handling
  for `process_kill_keeps_acknowledged_commits`, deterministic seed or statistically sound threshold
  for `deep_trees_read_equal_the_model_and_settle`).
- Both `ci.yml` and a full `nightly.yml` workflow run pass green on `main`.

## Outcome

All live CI/Nightly failures, all three logged flakes, and two additional real engine issues
surfaced during verification are fixed and verified on the full hosted matrix (`a9ee07b`):

1. **Nightly `drop_column_completes_at_small_scale` (`crates/rizzdb-bench/tests/experiments.rs`):**
   Confirmed no engine bug (`puts.2 == 0`, zero `payload` values remain in runs). `JsonShredded`
   compressed the 50%-null `{"n":0..1000,"tag":"t0..t9"}` JSON column 6× tighter than row LSM
   (`26.4 KiB` out of `318.6 KiB`, `ratio = 0.917`), so dropping it removes ~8.3% rather than >15%
   of the column run. Updated the `Column` target ratio from `0.85` to `0.95` (matching `Lsm`).
2. **CI 15 s timeout `bulk_load_row_and_column_reopen_wal_replay_and_indexes` (`crates/rizzdb/tests/bulk_load.rs`):**
   `open_db` used `DatabaseConfig::default()` (`wal_segment_size: None`, 64 MiB preallocated WAL
   segments across 8 opens/rollovers = ~512 MiB of `fsync`s in one test). Switched `open_db` to
   `wal_segment_size: Some(64 * 1024)` (still exercising real `StdVfs` WAL preallocation, rollover,
   and replay), cutting local runtime from `3.32 s → 0.86 s` (all 4 tests `6.18 s → 1.89 s`).
3. **Flake `process_kill_keeps_acknowledged_commits` (`crates/rizzdb-txn/tests/process_kill.rs`):**
   Added a `checkpointed` marker written by `child()` after `engine.checkpoint()`. If heavy host
   CPU/IO load starves every random 0–150 ms kill before any checkpoint lands in the first half of
   iterations (`loaded_runs == 0`), subsequent iterations wait for a checkpoint (or 3 checkpoints
   for LSM when `runs_seen == 0`) before applying the random kill delay. Verified with the prior
   failing seed `2454167516836694479` across `Reference`, `Lsm`, and `Column`.
4. **Flake `json_path_operators_typed_extractors_cast_and_expr_group_by` (`crates/rizzdb-query/tests/sql.rs`):**
   Confirmed already fixed in `ISS-sk2j` (`wait_ordered_indexes_ready`); scanned all integration
   tests across `crates/*/tests/*.rs` and confirmed no other `CREATE INDEX` + `EXPLAIN` test is
   missing an index-readiness wait.
5. **Flake `rizzdb-lsm::tree::deep_trees_read_equal_the_model_and_settle` (`crates/rizzdb-lsm/tests/tree.rs`):**
   LZ4 + key-prefix run compression shrank run bytes enough that `deep_config` (`level_base_bytes:
   256, run_target_bytes: 400`) dropped `depth >= 3` hits to `19/32` (near the 50% knife edge).
   Lowered `deep_config` to `level_base_bytes: 128, run_target_bytes: 200`, raising `depth >= 3`
   hits to `25/32` while keeping `every_kind_occurs_in_random_histories` green across L0–L6.
6. **Bonus Nightly failure `handover_builds_stream_within_two_chunks` (`crates/rizzdb-core/src/batch.rs`, `crates/rizzdb-lsm/src/colscan/{entries.rs,mod.rs}`):**
   Previously masked by `drop_column` fail-fast; eager `EntriesTextDict` promotion at the end of
   `next_chunk` plus `Vec→Arc` double allocation in `Dict::build_lookup` peaked transient heap at
   `68 KiB` vs. `64 KiB` bound at 25k rows. Allocated `Arc<[u32]>` directly in place via
   `Arc::get_mut` in `Dict::build_lookup` and deferred `EntriesTextDict` promotion to the start of
   the next `next_chunk` (after the caller drops the previous `Batch`, skipping promotion on the
   final chunk), cutting transient peak from **`68 KiB → 41 KiB`** (`verdict: within bounds` across
   default, `lsm-tiny`, and `storage-column`).
7. **Bonus race condition `Database::wait_indexes_ready` (`crates/rizzdb/src/lib.rs`):**
   Captured a stale `ts` before waiting for ordered indexes; ordered `IndexReady` commits advanced
   `visible_ts` past a concurrently built bitmap index's lower coverage bound, causing
   `wait_for_index` to return `false` immediately (`memory_endpoint_reports_rss...` failed after
   3.05 s despite a 300 s timeout). Fixed `wait_indexes_ready` to wait for ordered indexes first
   and retry bitmap waits with a fresh `visible_ts()` whenever a concurrent commit advances it.

### Verification (hosted CI + full Nightly matrix on `a9ee07b`)
- **Hosted CI (`48138313703`):** `fast` green in `2m 52s`, `frontend` green in `17s`.
- **Hosted PG Drivers E2E (`48138313673`):** green in `1m 3s`.
- **Hosted Deploy demo (`48138895213`):** green in `6m 4s`.
- **Hosted Nightly (`48138314155`):** all 4 matrix jobs green — `full` (`23m 1s`: workspace nextest,
  doctests, release clippy, all 45 loom tests, rustdoc default & `--all-features`,
  `check-bench-plain.py`, single-crate checks), `lsm-tiny` (`25m 53s`), `storage-column`
  (`24m 6s`), `differentials` (`6m 53s`).
- No ADR or `README.md` update required (test stability and internal memory/race bug fixes within
  existing contracts).


