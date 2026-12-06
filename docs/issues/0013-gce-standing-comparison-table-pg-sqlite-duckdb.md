---
id: ISS-0013
title: "GCE standing comparison table (PG, SQLite, DuckDB)"
status: done
priority: P1
milestone: MS-0007
depends: [ISS-0010]
closed: 2026-12-06
---

# ISS-0013 — GCE standing comparison table (PG, SQLite, DuckDB)

## Goal

- Full GCE standing comparison table ([comparison-table.md](../experiments/comparison-table.md))
  driver for PostgreSQL (4-thread OLTP), SQLite (1 M rows) and DuckDB (10 M analytics), and the
  first dated GCE host column.
- From the suggestion box (2026-11-28): the protocol's "current DuckDB release" is "the
  newest release that publishes `duckdb_cli-linux-amd64.zip`" (2.0.x tags publish none; v1.5.6
  is pinned), found without the GitHub API (closed to the sandbox); the results documents keep
  a per-command wall-time table, so a suite's planned time can be computed from the repository.

## Outcome

- Built the unified measurement driver (`crates/rizzdb-bench/src/standing.rs`,
  `tools/standing-driver/`), orchestration & SHA-256 verification runner
  (`scripts/bench/standing_table.py` + `scripts/tests/standing_table_test.py`), and the
  `"standing-table"` GCE suite in `scripts/bench/gce_startup.py` (commit `1059575`).
- Executed the full standing-table suite on GCE `c3-standard-4-lssd` (GitHub Actions `Bench`
  run `47711429525`, `status=ok`, total wall time `2,180 s` / 36m 20s) and recorded the first
  dated host column in [comparison-table.md](../experiments/comparison-table.md) and complete
  per-seed / per-operation breakdown + pinned versions/hashes + per-command wall times in
  [issue-13-results.md](../experiments/issue-13-results.md):
  - **OLTP (4 threads) vs PostgreSQL 15.20:** RizzDB `32,070.1 tx/s` vs PG `25,589.4 tx/s`
    (`1.25x`), p50/p99/p99.9 `114.3 / 314.6 / 2,340.9 µs` vs `148.3 / 474.8 / 2,380.3 µs`.
  - **Embedded (1 thread) vs SQLite 3.46.0:** RizzDB `17,067.3 tx/s` vs SQLite `9,830.1 tx/s`
    (`1.74x`), p99 `142.7 µs` vs `2,121.0 µs` (`14.9x` lower tail latency).
  - **Analytics (10M `order_lines`, settled, `results_agree=true`) vs DuckDB v1.5.6 / v1.1.3:**
    Q1 `23.13 ms` (`1.93x` vs v1.5.6 1t), Q2 `44.94 ms` (`1.12x` vs v1.5.6 1t), Q3 `40.48 ms`
    (`1.19x` vs v1.5.6 1t).
