---
id: ISS-0126
title: "The comparison measures group commit: several writers at once"
status: done
priority: P3
milestone: MS-0008
depends: []
split-from: ISS-0124
created: 2026-12-06
closed: 2026-12-06
---

# ISS-0126 — The comparison measures group commit: several writers at once

## Goal

- The comparison's write class (ISS-0095, measured on real disks in ISS-0124) commits from
  one connection, and its mixed class has one writer at a fixed rate. It does not show what
  several writers committing at once get: RizzDB's log groups their commits into one sync,
  SQLite has one writer, DuckDB and ClickHouse have their own ways.
- When closed: `compare.py` has a case with 2, 8 and 32 connections each inserting a row
  and committing (rows a second and the 99th percentile of a commit), run by the VM suite
  `compare-write` on both disks, with the figures in `docs/experiments/engine-comparison.md`.

## Outcome

Added `2`, `8`, and `32` concurrent-writer single-row commit cases (`insert a row, N writers at
once`) to `scripts/bench/compare/compare.py` and `crates/rizzdb-bench/src/bin/sqlbench.rs`
(synchronized at a barrier, disjoint primary keys per writer, 3 s cap per case), reporting both
median commit latency in the main `write` table and `rows/s; p99 ms` in a companion table.

Ran `bench.yml -f suite=compare-write` on `c3-standard-4-lssd` (`compare-write-20261206-efcf18a-1`,
run `47694333796`, NVMe `fdatasync` p50 `88.6 µs`, `pd-balanced` p50 `954.4 µs`), recorded in
`docs/experiments/engine-comparison.md`:

- **Local NVMe (`rows/s; p99 ms`):**
  - 2 writers: RizzDB row `5,484/s; 4.98 ms`, col `9,995/s; 2.19 ms`, DuckDB `1,297/s; 3.04 ms`,
    SQLite `2,713/s; 4.55 ms`, ClickHouse `565/s; 4.51 ms`.
  - 8 writers: RizzDB row `25,779/s; 2.26 ms`, col `29,674/s; 2.20 ms`, DuckDB `1,497/s; 9.24 ms`,
    SQLite `3,289/s; 32.88 ms`, ClickHouse `543/s; 15.81 ms`.
  - 32 writers: RizzDB row `44,697/s; 2.28 ms`, col `44,765/s; 2.32 ms`, DuckDB `1,304/s; 51.91 ms`,
    SQLite `3,088/s; 90.46 ms`, ClickHouse `517/s; 86.15 ms`.
- **`pd-balanced` (`rows/s; p99 ms`):**
  - 2 writers: RizzDB row `3,014/s; 1.76 ms`, col `3,059/s; 1.24 ms`, DuckDB `827/s; 3.19 ms`,
    SQLite `2,500/s; 4.47 ms`, ClickHouse `567/s; 4.45 ms`.
  - 8 writers: RizzDB row `11,816/s; 0.842 ms`, col `11,949/s; 0.982 ms`, DuckDB `792/s; 24.09 ms`,
    SQLite `1,598/s; 50.55 ms`, ClickHouse `551/s; 15.60 ms`.
  - 32 writers: RizzDB row `37,362/s; 1.85 ms`, col `35,618/s; 2.11 ms`, DuckDB `722/s; 162 ms`,
    SQLite `1,303/s; 259 ms`, ClickHouse `524/s; 88.80 ms`.

