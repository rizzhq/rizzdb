---
id: ISS-0080
title: "compact_table_rewrites_flushed_runs_into_larger_row_groups fails under tiny LSM settings"
status: done
priority: P1
milestone: MS-0009
depends: []
created: 2026-12-04
closed: 2026-12-10
---

# ISS-0080 — compact_table_rewrites_flushed_runs_into_larger_row_groups fails under tiny LSM settings

## Goal

- `RIZZDB_LSM_TINY=1 cargo nextest run --workspace` fails one test,
  `rizzdb::facade_and_server compact_table_rewrites_flushed_runs_into_larger_row_groups`:
  "Column: chunks read 2000 before, 525 after", where the test asks for at most a quarter
  (500). Seen on 2026-12-04 on `main` at 31d88ec (before ISS-0068's change, and the same
  after it); the test passes with the default settings.
- When closed: the test holds under tiny settings (its bound follows the settings' group
  sizes, or the compaction's output does), and the nightly `lsm-tiny` job is green.

## Behavior

- Remove the ad-hoc `RIZZDB_LSM_TINY` `3×` vs. `4×` magic-multiplier branch in
  `facade_and_server::slow::compact_table_rewrites_flushed_runs_into_larger_row_groups`.
- Compute the post-compaction chunk bound directly from `rizzdb_txn::LsmConfig::default()`:
  - Let `ratio = (deep_entries / shallow_entries).min(deep_bytes / shallow_bytes)` (`16` under
    standard settings, `4` under tiny settings).
  - Every closed deep row group except at most one trailing partial group per output run holds at
    least `ratio` times the entries or estimated bytes of a shallow flush group, and `compact_all`
    splits output runs at `run_target_bytes` (plus at most one run per active LSM level).
  - Derive `max_output_runs` from the bytes written by `compact_table` (`compaction_bytes` delta
    divided by `run_target_bytes`, plus level boundary tails) and assert
    `chunks_after <= chunks_before.div_ceil(ratio) + max_output_runs` and `chunks_after < chunks_before`
    uniformly across both standard and tiny configurations (plus `chunks_after == 1` whenever the
    entire table fits in a single deep group and single target run).

## Tests

- `cargo nextest run -p rizzdb --test suite compact_table_rewrites_flushed_runs_into_larger_row_groups`
  passes under default settings (`chunks_after == 1`).
- `RIZZDB_LSM_TINY=1 cargo nextest run -p rizzdb --test suite compact_table_rewrites_flushed_runs_into_larger_row_groups`
  passes under tiny settings (`chunks_before == 2000`, `chunks_after == 525 <= 500 + max_output_runs`),
  and `RIZZDB_LSM_TINY=1 cargo nextest run -p rizzdb` passes cleanly.

## Outcome

- Replaced the hardcoded `RIZZDB_LSM_TINY` `3×` vs. `4×` multiplier branch in
  `facade_and_server::slow::compact_table_rewrites_flushed_runs_into_larger_row_groups`
  (`crates/rizzdb/tests/suite/facade_and_server.rs`) with a bound derived directly from
  `rizzdb_txn::LsmConfig::default()` (`group_entries`, `group_bytes`, `run_target_bytes`) and the
  `compaction_bytes` delta written by `Database::compact_table`, accounting for at most one
  trailing partial row group per target-sized output run and deep level (`L1..=L6`), while still
  asserting `chunks_after == 1` whenever the table fits in a single deep group and target run.
- Verified under both default settings and `RIZZDB_LSM_TINY=1` (full `-p rizzdb` package pass),
  plus `scripts/check-closeout.py --fast` (`69.7 s`).
