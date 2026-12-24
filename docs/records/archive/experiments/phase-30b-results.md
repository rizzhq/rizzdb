# Phase 30b results — close measurement

Close measurement protocol of the [Phase 30b spec](../phases/phase-30b-self-driving-engine.md)
(steps 1–4; the current-DuckDB column is cut; e-shop runs are 240 s, decision-log row 130).
Layout, P2 targets and P2 figures from [phase-27-results.md](phase-27-results.md). Raw files:
[`raw/p3-close-1`](../../experiments/raw/p3-close-1). Every figure is read from a raw file named above its table;
"P2" is the Phase 27 figure (`p27-p2-1..3`, 120 s e-shop runs).

| | |
| --- | --- |
| Run / suite | `p3-close-1` / `p3-close`, `status` `ok`, no failures file |
| Commit | `73717d56e643ad298f1fce74bb30cdbde68e1ddd` (`host.txt`) |
| Machine | GCE `c3-standard-4-lssd`, us-central1-a, Xeon Platinum 8481C, kernel `6.1.0-56-cloud-amd64` (as P2), NVMe `/mnt/nvme`, pd `/mnt/pd` (`host.txt`) |
| Date | 2026-11-29 (`run.log`) |
| Total run time | 17:32:53 → 21:04:28 UTC = 3 h 31 min 35 s (3.59 machine-h; build 57 s) (`run.log`, `host.txt`) |
| Cost | Not computed from host data (no price in the raw files). At `bench-gcp.md`'s $0.08–0.09/h Spot rate: ≈ $0.29–0.32; at P27's all-in $0.26/h: ≈ $0.93; boot and teardown not included; billing not read. Protocol budget ≤ $5. |

"Median" is the median of seeds 1, 2, 3. Target column: P2's gate, "met / not met".

## Criterion 1 — closed loop and facet (`eshop-nvme-s1..3.txt`, 240 s, 8 clients)

| Figure | s1 | s2 | s3 | Median | P2 median | Target | Verdict |
| --- | --- | --- | --- | --- | --- | --- | --- |
| commits/s | 1 531 | 1 568 | 1 574 | **1 568** | 1 341 | ≥ 72 | met |
| filtered facet p99 (ms) | 13.510 | 13.172 | 13.174 | **13.174** | 14.643 | ≤ 338, median and every run | met |
| facet `NotCovered`; dirty inserts brand … material | 0; 0 | 0; 0 | 0; 0 | 0; 0 | 0; 0 | 0; 0 | met |

Window line of each run (the same files, `measuring window:`):

| Run | Verdict | Flushes | Compactions | Checkpoints | GC passes | WAL retained start → end |
| --- | --- | --- | --- | --- | --- | --- |
| `eshop-nvme-s1` | steady | 15 | 15 | 1 | 237 | 16 MiB → 32 MiB |
| `eshop-nvme-s2` | steady | 16 | 15 | 1 | 237 | 16 MiB → 32 MiB |
| `eshop-nvme-s3` | steady | 16 | 14 | 1 | 238 | 16 MiB → 32 MiB |
| `eshop-half-nvme-s1` | **not steady (no checkpoint)** | 8 | 7 | 0 | 239 | 16 MiB → 48 MiB |
| `eshop-half-nvme-s2` | **not steady (no checkpoint)** | 8 | 7 | 0 | 239 | 16 MiB → 48 MiB |
| `eshop-half-nvme-s3` | **not steady (no checkpoint)** | 8 | 7 | 0 | 239 | 16 MiB → 48 MiB |

**The three half-load runs are "not steady (no checkpoint)": no checkpoint fired in their 240 s
window, so their p99 and p99.9 below hold no checkpoint.** They are reported as they are and not
replaced (protocol step 4). The closed-loop windows each hold one checkpoint, not the three of
protocol step 1 (decision 130).

## Criterion 1 — checkout at 50 % load (`eshop-half-nvme-s1..3.txt`)

Rate used (`eshop-half-rate-sN.txt`): 2 106, 2 157, 2 162 ops/s. Achieved: 2 150, 2 201, 2 206
ops/s = 51.0, 51.0, 51.0 % of the same seed's closed loop (target 50 % ± 5 %: met, every run).

Paced latency (from the scheduled start; first op table of each file):

| Checkout | s1 | s2 | s3 | Median | P2 median (runs 1, 2, 3) | Target | Verdict |
| --- | --- | --- | --- | --- | --- | --- | --- |
| p50 | 384.5 µs | 378.4 µs | 346.8 µs | 378.4 µs | not in P27 document | | |
| p99 | 4.792 ms | 4.789 ms | 4.680 ms | **4.789 ms** | 4.514 ms (4.544, 4.514, 4.511) | ≤ 10 ms | met; **worse than P2** |
| p99.9 | 9.556 ms | 10.145 ms | 9.286 ms | **9.556 ms** | 86.1 ms (86.1, 38.1, 87.4) | no gate | better than P2 |
| max | 31.573 ms | 34.505 ms | 31.297 ms | 31.573 ms | 184.6, 192.9, 179.3 ms | no gate | better than P2 |

Service time (from execution start; the second op table of each file):

| Checkout | s1 | s2 | s3 | Median | P2 median (runs 1, 2, 3) |
| --- | --- | --- | --- | --- | --- |
| p50 | 306.1 µs | 300.8 µs | 271.7 µs | 300.8 µs | not in P27 document |
| p99 | 1.872 ms | 1.920 ms | 1.583 ms | 1.872 ms | 2.330 ms (2.330, 2.679, 2.191) |
| p99.9 | 5.626 ms | 6.157 ms | 5.923 ms | 5.923 ms | not in P27 document |
| max | 11.700 ms | 33.498 ms | 22.511 ms | 22.511 ms | = scheduled max (P27 note) |

## The largest `commit()` (`commit-disk-prealloc-{nvme,pd}-s1..3.txt`)

The e-shop output has no `commit()` maximum: **not in the raw output**. P2's figure is
`commit-disk`'s `commit_max`; here it is the largest over the W = 1…16 runs of both
preallocated outputs of a seed (NVMe is the largest in every seed).

| | s1 | s2 | s3 | Median | P2 (runs 1, 2, 3) | Target | Verdict |
| --- | --- | --- | --- | --- | --- | --- | --- |
| max commit (ms) | 41.547 | 34.989 | 37.575 | **37.575** | 38.6, 36.0, 38.6 | < 100, every run | met; s1 **worse than P2** |

## Criterion 6 — write amplification (`wa-lsm-100-s1..3.txt`, `wa-eq-s1.txt`, `wa-eq-100-s1.txt`)

Ratio = `with_debt_over_wal` (with debt ÷ WAL only). Window = `write_amplification[1]` ÷ `[0]`.

| Command | Run | WAL only | Window ÷ WAL | With debt ÷ WAL | Checkpoint fired? |
| --- | --- | --- | --- | --- | --- |
| `wa-lsm-100` (600 s) | s1 | 2.440 | 1.367 | 14.066 | harness: 59; engine (`freezes_checkpoints`): `[0,0,0]`; flushes 0 |
| | s2 | 2.438 | 1.367 | 14.026 | harness: 59; engine `[0,0,0]`; flushes 0 |
| | s3 | 2.432 | 1.366 | 14.035 | harness: 59; engine `[0,0,0]`; flushes 0 |
| | median | | **1.367** | **14.035** | P2: 1.37 and **15.47** (reported, no gate) |
| `wa-eq` (600 000 commits, 977/s) | s1 | 2.436 | 2.641 | **4.162** | harness: 100; engine `[0,0,0]`; flushes 4 |
| `wa-eq-100` (100/s) | s1 | 2.435 | 2.926 | **4.451** | harness: 100; engine `[0,0,0]`; flushes 4 |

| Gate | New (one seed, s1) | P2 | Target | Verdict |
| --- | --- | --- | --- | --- |
| `wa-eq-100` `r` | 4.451 | median 4.159 (4.444, 4.159, 4.159) | ≤ 10 | met; **worse than P2** |
| `wa-eq` `r` | 4.162 | median 4.161 | | **worse than P2** (by 0.001) |
| `wa-eq-100` ÷ `wa-eq` | 1.069 | 0.9995 | [0.833, 1.2] | met; **farther from 1 than P2** |

A "checkpoint fired" here means the harness's `--checkpoint-commits` checkpoints (59 and 100
calls); the engine's own checkpoint and WAL-retention freeze (`freezes_checkpoints`) did not
fire in any of the five runs, as in P2 (`p26-post`). The equal-work pair has one seed, so no
median of three exists for it.

## Analytics at 10 M lines (`eshop-analytics.txt`, `duckdb.txt`, `crosscheck.txt`)

RizzDB warm is the bench's `warm_median`; DuckDB warm is the median of the 3 rounds, whole ms
(DuckDB v1.1.3, `duckdb-install.txt`); "default threads" is `threads=4` in `duckdb.txt` (4 CPUs).
One run each (analytics is not seeded).

| | RizzDB | DuckDB 1 thread | × | DuckDB default (4) | × |
| --- | --- | --- | --- | --- | --- |
| Q1 warm | 58.940 ms | 10 ms | 5.89 | 6 ms | 9.82 |
| Q2 warm | 98.143 ms | 36 ms | **2.73** | 17 ms | 5.77 |
| Q3 warm | 75.649 ms | 33 ms | **2.29** | 16 ms | 4.73 |
| Q1 cold | 135.029 ms | 73 ms | 1.85 | 49 ms | 2.76 |
| Q2 cold | 241.855 ms | 126 ms | 1.92 | 70 ms | 3.46 |
| Q3 cold | 278.784 ms | 137 ms | 2.03 | 81 ms | 3.44 |

| Figure | New | P2 (median of 3) | Target | Verdict |
| --- | --- | --- | --- | --- |
| Q2 ÷ DuckDB 1 thread, warm | 2.73 | 2.77 | ≤ 3 × | met |
| Q3 ÷ DuckDB 1 thread, warm | 2.29 | 2.37 | ≤ 3 × | met |
| RizzDB Q1 warm | 58.94 ms | 58.43 ms | no gate | **worse than P2** |
| RizzDB Q2 / Q3 warm | 98.14 / 75.65 ms | 99.71 / 75.7 ms | no gate | better |
| DuckDB 1 thread Q1 / Q2 / Q3 warm | 10 / 36 / 33 ms | 9–10 / 35–36 / 32 ms (runs 1–3) | | Q3 1 ms above (DuckDB, not RizzDB) |
| cold figures, DuckDB default threads | | not in P27 document | no gate | |

Crosscheck (`crosscheck.txt`, `compare-results.py --min-rows 1`): **q1 equal (1 row), q2 equal
(500 rows), q3 equal (500 rows)** — the cross-check passes. The `checks` sums in
`eshop-analytics.txt` equal DuckDB's printed q1, q2, q3 values (`duckdb.txt`).

## commit-disk and fio (medians of 3; `commit-disk-*-s1..3.txt`, `fio-gate.txt`)

Every one of the 12 outputs is `valid: true` with `over_100ms` 0 (P2: 4 of 4 per run).

| Figure | s1, s2, s3 | Median | P2 median | Target | Verdict |
| --- | --- | --- | --- | --- | --- |
| W16 ÷ W1, preallocated, NVMe | 4.559, 4.575, 4.518 | **4.559 ×** | 4.47 × | ≥ 4 × | met |
| W16 ÷ W1, preallocated, pd | 7.453, 7.370, 6.839 | **7.370 ×** | 6.79 × | ≥ 4 × | met |
| W16 ÷ W1, no preallocation, NVMe | 6.939, 6.746, 6.643 | 6.746 × | 6.74 × | reported | not worse |
| W16 ÷ W1, no preallocation, pd | 7.248, 8.205, 7.134 | 7.248 × | 8.37 × | reported | **worse than P2** |
| fio fdatasync p50, NVMe fresh / overwrite | 85.5 / 78.3 µs | | 75 / 75 µs (run 1) | | **worse than P2** |
| fio fdatasync p50, pd fresh / overwrite | 946.2 / 288.8 µs | | 856 / 272 µs (run 1) | | **worse than P2** |

fio ran once (`fio-gate.txt`); ratios are `commits_per_s` of `A W=16` ÷ `A W=1` in each file.

## Regressions against P2

Figures worse than P2's, each beside P2's. No gate is missed by any of them.

| # | Figure | New | P2 |
| --- | --- | --- | --- |
| 1 | Half-load checkout p99, paced, median (every run is above P2's matching run) | 4.789 ms (4.792, 4.789, 4.680) | 4.514 ms (4.544, 4.514, 4.511) |
| 2 | Largest commit, seed 1 (median 37.575 ms is below P2's 38.6) | 41.547 ms | 38.6 ms (P2's largest run) |
| 3 | `wa-eq-100` `r`, one seed | 4.451 | 4.159 (median) |
| 4 | `wa-eq` `r`, one seed | 4.162 | 4.161 |
| 5 | `wa-eq-100` ÷ `wa-eq` | 1.069 | 0.9995 |
| 6 | RizzDB Q1 warm, 10 M | 58.940 ms | 58.43 ms |
| 7 | commit-disk W16 ÷ W1, no preallocation, pd (reported only) | 7.248 × | 8.37 × |
| 8 | fio fdatasync p50 (machine figure, reported only) | NVMe 85.5 / 78.3 µs, pd 946.2 / 288.8 µs | NVMe 75 / 75 µs, pd 856 / 272 µs (run 1) |

## Not in the raw output

- The largest `commit()` of an e-shop run (only `commit-disk`'s `commit_max` exists).
- P2 figures for checkout p50 (paced and service), service p99.9, cold analytics and DuckDB at
  default threads: not in `phase-27-results.md`.
- A billed cost; a median of three for `wa-eq` and `wa-eq-100` (one seed each).
