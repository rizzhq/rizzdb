---
id: MS-0008
title: "Measured against PostgreSQL, SQLite and DuckDB"
status: done
created: 2026-12-03
closed: 2026-12-06
---

# MS-0008 — Measured against PostgreSQL, SQLite and DuckDB

## Goal

RizzDB is fast in the use cases where the best products are: serving reads as SQLite,
analytic scans as DuckDB and ClickHouse, on the same data and statements. The engine
comparison ([experiments/engine-comparison.md](../experiments/engine-comparison.md)) says how
far it is from each, and the largest gaps close, the largest first.

Made active by the user on 2026-12-04, who set the direction (the comparison and the gaps
matter, exact targets less) and two decisions: the order of work proposed in the comparison
(`IN` on a key; dictionary codes, multi-column pushdown and hash aggregation; `LIKE` and
`DISTINCT` aggregates), and **row-primary stays the default storage of a table**, so the row
scan (IS-0086) is part of the work.

## Exit criteria

**Proposed on 2026-12-04, not yet confirmed by the user** (who asked for the comparison to
lead rather than fixed figures). Baselines are the first results (run `cmp-1372c4f-1` and the
session run of the same day).

| # | Criterion | Target | Baseline |
| --- | --- | --- | --- |
| C1 | Every statement of the comparison runs and returns the references' rows | all | `COUNT(DISTINCT)` is a parse error |
| C2 | Serving class, files in memory, both storages | each query ≤ 2 × the fastest engine | `IN` list of keys 359 × (column-primary) and a full scan (row-primary); full row by key from a column-primary table 39 ×; the rest ≤ 5 × |
| C3 | Scan class, column-primary tables | each query ≤ 3 × the fastest engine | 1.3–6 × on numbers; text 16–35 ×; two predicates 10 ×; two grouping keys 9–19 ×; `LIKE` 125–160 × |
| C4 | Scan class, row-primary tables (the default) | each query ≤ 2 × SQLite, the row store of the comparison | 2.5–3.6 s whatever the query: 2–40 × SQLite |
| C5 | Writes and a mixed read and write load are in the comparison, with an issue per gap | measured | not measured (IS-0095) |

## Protocol

- The engine comparison's, fixed in [experiments/engine-comparison.md](../experiments/engine-comparison.md):
  `scripts/bench/compare/compare.py`, synthetic data of 1M rows, RizzDB (row-primary and
  column-primary), DuckDB, SQLite and ClickHouse embedded in one process, one thread, rows
  compared across engines.
- **Figures that count:** the Cloud Run job (1 vCPU / 512 MiB, three fresh instances per
  engine and class, the median of their medians) for the scan class and the first query; the
  same script in the session for C2, where the job measures the file system's cold reads.
- Each issue measures its queries before and after in the session and adds a case that is
  not the benchmark's ([process, "Measurements"](../development-process.md#measurements));
  the job runs at an issue's close when its figure decides a criterion, and for the
  milestone's outcome.
- A new query or engine in the comparison is added with a dated note; the figures of earlier
  runs are not edited.

## Scope

In: the read paths the comparison exercises (scans, filters, aggregates, joins, point and
index reads, SQL the references accept), then writes and the mixed load once measured. The
PostgreSQL comparison and the measurement host's standing table (IS-0013) stay in the
milestone and wait for the server work of MS-0007. Out: parallel execution beyond what
IS-0016 decides, new storage formats.

## Outcome

Closed on 2026-12-06 after `compare-write-20261206-efcf18a-1` (GCP `c3-standard-4-lssd`, local
NVMe `fdatasync` p50 `88.6 µs` and `pd-balanced` p50 `954.4 µs`, full tables in
[engine-comparison.md](../experiments/engine-comparison.md)):

- **C1 (correctness):** All statements across `scan`, `serving`, `write`, `mixed`, and `cold`
  run and match all five engines' digests (`yes` on every row).
- **C2 (serving):** In SQLite's class (`0.011–0.165 ms`), ahead of SQLite on projected PK
  point reads (`0.011 ms`), `indexed equality, limit 20` (`0.038 ms`), and
  `indexed equality, aggregate` (`0.388 ms` column / `4.52 ms` row after IS-0098).
- **C3 (column-primary scans):** Ahead of DuckDB on 9/19 statements (`group by two keys`
  `8.71 ms` vs `13.57 ms`, `LIKE` `7.95 ms` vs `35.33 ms`, `COUNT(DISTINCT)` `3.35 ms` vs
  `5.23 ms`, `group by 100k, top 10` `22.31 ms` vs `22.09 ms`) and within `1.2–2.1×` on the
  rest, using 3.6× less peak memory (`140 MiB` vs DuckDB `501 MiB`).
- **C4 (row-primary scans):** `110–183 ms` (down from `2500–3600 ms`), faster than SQLite on
  11/19 scan statements, peak memory `115 MiB`.
- **C5 (writes, group commit & mixed load):** Fastest on durable single-row commits on both
  NVMe (`0.088–0.158 ms`) and `pd-balanced` (`0.288–0.383 ms`), bulk load faster than SQLite
  (`4.48–6.29 s`), leading mixed reads beside 197 writes/s, and with 32 concurrent writers
  (IS-0126) sustaining **44,765 rows/s (p99 2.32 ms) on NVMe** and **37,362 rows/s
  (p99 1.85 ms) on `pd-balanced`** (14.5×–28.7× SQLite's throughput and 39×–140× lower p99).

Carry-over dispositions approved by the user:
- `IS-0013` (standing PostgreSQL comparison) moved to `MS-0007`, where the wire server lands.
- `IS-0016` (parallel scan execution) moved to `MS-0010`.
- `IS-0118` closed with `ADR-0045` (binaries stay on the system allocator).
- Remaining 12 lower-priority optimization ideas (`IS-0018`, `IS-0029`, `IS-0074`,
  `IS-0075`, `IS-0077`, `IS-0097`, `IS-0103`, `IS-0105`, `IS-0108`, `IS-0113`,
  `IS-0115`, `IS-0121`) moved to the unscheduled backlog (no milestone).

