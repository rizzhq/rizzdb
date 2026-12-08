---
id: ISS-tcst
title: "Fix live CI/Nightly failures and eliminate fast-tier test flakiness"
status: in-progress
priority: P0
milestone: MS-0018
depends: []
created: 2026-12-08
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

