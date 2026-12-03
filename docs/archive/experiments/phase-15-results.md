# Phase 15 results

Final measurements and campaign of Phase 15 ([spec](../phases/phase-15-column-primary-tables.md),
work item 5): every measured exit criterion three times, from release binaries of commit
`ce3d347` built in a separate worktree (2026-11-14, 01:20–03:10 UTC), one run at a time. Item
4's first measurements and their comparison with the estimates are in the spec's
implementation notes (item 4).

**Machine:** 4 cores (x86_64), 15 GB RAM, Linux 6.18 in a cloud VM. Release profile;
`release-checked` (release with debug assertions) for the crash campaign. The column-scan,
latency and first write-amplification runs of the scheduled sequence overlapped builds of
Phase 16 work in the main checkout; they were discarded and rerun after the sequence with no
build running (the figures below are the reruns; the discarded files are kept with the run
logs).

## Summary

| Criterion | Target | Measured (3 runs) | Estimate | Verdict |
| --- | --- | --- | --- | --- |
| 3: crash loop `--storage column --iterations 20`, seeds 1–10 (`release-checked`) | 20/20 per seed | **200/200** recoveries at the acknowledged commit | — | **Met** |
| 3: process kill with a column table | 20/20 (debug and release) | 20/20 debug (definition of done), 20/20 release | — | **Met** |
| 4: 4× run `--storage column` (64 MiB budget, `StdVfs`, seeds 1–3) | heap ≤ 128 MiB at every sample; every read checked | max **54.2–56.3 MiB** (workload); 0 of 384–393 samples above | ≈ 100 MiB | **Met** |
| 4: fourth reader (columnar scans, filter of 100 keys) | reported | 237–240 scans, p50 **254–266 ms**, max 375–405 ms, 269–272 MB read per scan | 1–3 s | Reported |
| 4: reader throughput | reported against 13b | 1.66–1.75 M reads in 300 s against 13b's 2.84–2.88 M: **0.58–0.61×** | 0.5–1× | Reported |
| 5: `SUM(value)`, `COUNT(*)` by category (1 M rows, warm) | column ≤ 0.5 × row | ratios **0.12–0.13** and **0.23–0.26** | 0.1–0.2 | **Met** |
| 5: run bytes on disk | reported | row tree **0.333–0.334**, both trees 0.550 | ≈ 0.3 | Reported |
| 6: latency 60 s, three runs | p99.9 hold ≤ 1 ms (all but `Commit`); `commit()` p99 ≤ 5 ms | holds ≤ 64 µs; `commit()` p99 **177–225 µs** | unchanged (190–239 µs) | **Met** |
| 7: write amplification 600 s, `--l0-phase` 1–3 | debt-inclusive ≤ 10 × WAL-only | **4.71× / 4.62× / 4.60×** | 3.9× ± 1 | **Met** |

## Criterion 3: crash safety

`rizzdb-experiment crash --storage column --iterations 20 --seed S` (20 000 rows, the crash
loop's column table, `release-checked`): every one of the 200 iterations recovered at the
acknowledged commit (no in-flight commit recovered; 0–2 unknown outcomes per seed, each
resolved by the recovery); per seed 1 568–2 180 commits, 39–69 checkpoints, 19–20
re-persists, 118–178 derived files checked, 17–20 recoveries loading persisted
representations, 214–292 compactions. `cargo nextest run --release -p rizzdb-txn --test
process_kill`: the column-table test 20/20 (and the LSM and reference tests). The SimVfs
crash-at-every-operation tests of item 2b are part of every push's definition of done.

## Criterion 4: data 4× the memory budget

`rizzdb-memory larger-than-memory --budget-mib 64 --seconds 300 --storage column --seed S`:
1 186 000 rows (268.7 MB live encoded), 300 s at 2 000 commits/s with three readers and the
fourth (columnar) reader.

| Seed | Heap max (MiB): load / workload / reopen / verification | Fourth reader: scans, p50 / p99 / max, MB per scan | Reads (by key, by `RowId`, ranges, chunks) | Reopen | Verification (point, columnar) |
| --- | --- | --- | --- | --- | --- |
| 1 | 21.9 / **54.9** / 28.3 / 42.8 | 240, 254 / 358 / 405 ms, 272 | 698 885 / 349 153 / 348 707 / 348 451 | 0.56 s | 1 318 446 keys, 13.0 s; 1 213 637 rows, 4.85 s |
| 2 | 22.7 / **56.3** / 27.8 / 42.7 | 239, 254 / 352 / 375 ms, 269 | 680 366 / 339 839 / 339 306 / 339 593 | 0.51 s | 1 318 119 keys, 13.0 s; 1 212 583 rows, 4.85 s |
| 3 | 23.1 / **54.2** / 27.8 / 42.9 | 237, 266 / 379 / 392 ms, 270 | 661 483 / 331 588 / 331 716 / 331 736 | 0.45 s | 1 317 367 keys, 13.0 s; 1 211 855 rows, 5.01 s |

Ceiling 128 MiB (`budget + 64 MiB`); every read of the workload and every row of both
verifications matched the digest. The heap stays below the 13b LSM run's (67.7–67.8 MiB): the
cache holds fewer, larger column blocks at the fixed charge, and a columnar scan reads blocks
through `peek` without filling the cache.

## Criterion 5: columnar reads

`rizzdb-experiment column-scan --rows 1000000 --runs 3` (seeds 1–3; the L1 table, flushed and
compacted until no memtable and no level-0 run remain: column side 13 runs in L1, row side 5 in
L1 and 8 in L2; both key trees 12 + 1):

| Seed | `SUM(value)` column / row | `COUNT(*)` by category | `SUM(value) WHERE id < 100 000` | Row-tree bytes column / row |
| --- | --- | --- | --- | --- |
| 1 | 125 ms / 1 031 ms (0.12) | 326 ms / 1 248 ms (0.26) | 58 / 100 ms (0.58) | 24.0 / 71.9 MB (0.334) |
| 2 | 135 ms / 1 001 ms (0.13) | 294 ms / 1 294 ms (0.23) | 77 / 97 ms (0.79) | 24.0 / 71.9 MB (0.333) |
| 3 | 123 ms / 979 ms (0.13) | 297 ms / 1 182 ms (0.25) | 56 / 92 ms (0.60) | 24.0 / 71.9 MB (0.333) |

The filtered query decoded ≈ 200 250 values and skipped ≈ 1 799 750 by zone maps; it has no
target (both paths read a tenth of the table).

## Criterion 6: lock holds and latency

`rizzdb-experiment latency --seconds 60 --storage column`, three runs: single-row `commit()`
p50 / p99 / p99.9 40.2 / 176.8 / 706.9 µs, 43.9 / 225.4 / 656.8 µs, 43.6 / 203.7 / 779.7 µs;
p99.9 holds Store 32, Authority 64, Projection 1, Index 1, Registry 32, Subscription 16, Lsm 2
µs in every run (log2 bucket upper bounds); `Commit` 2.05 ms (excluded by the criterion).

## Criterion 7: write amplification

`rizzdb-experiment latency --seconds 600 --storage column --l0-phase K`:

| K | WAL / logical | (WAL + files + manifests) / logical | Debt-inclusive | × WAL-only | Run bytes per WAL byte | Row tree's share of the window's run bytes | Debt step's run bytes (row tree / all) |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | 2.339 | 9.44 | 11.01 | **4.71×** | 3.22 | 92.8 of 182.2 MB (51 %) | 28.0 / 28.0 MB |
| 2 | 2.338 | 9.23 | 10.79 | **4.62×** | 2.78 | 68.3 of 157.1 MB (43 %) | 28.1 / 28.1 MB |
| 3 | 2.338 | 8.38 | 10.75 | **4.60×** | 2.25 | 67.8 of 127.3 MB (53 %) | 28.1 / 56.8 MB |

Against the LSM table with persisted representations (Phase 14: 6.04× / 5.98× / 6.05×) the
column table saves ≈ 1.4 WAL-only units; the key tree, whose runs every flush and level-0
merge rewrites as often as the row tree's, writes about half of the run bytes (the estimate
assumed ≈ 20 %, item 4).
