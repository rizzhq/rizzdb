# Phase 27 results — P2 measurements

Exit 3 (GCP part) and exit 5 of the
[Phase 27 spec](../phases/phase-27-p2-measurements.md#goal-and-exit-criteria), measured as its
[Measurement](../phases/phase-27-p2-measurements.md#measurement) section describes. The local
part of exit 3 (criterion 5 and criterion 7's local parts) is in the spec's implementation
notes (item 27b/2). The Q3 profile and fix (27a) are notes 1 and 2 of the spec; their runs are
listed here for the spend.

- **Measured commit:** `556a9e35f1931665af1d3dddad43a1c2baa2ac94` (27a/2's engine `0766432`
  plus 27b/0's suites, note 3). Runs `p27-p2-1..3`, suite `p2`. `p27-p2-1` was read before
  `-2` and `-3` launched (decision 12); no bench fix followed, so the set did not restart.
- **Earlier Phase 27 runs:** `p27-profile-1` (suite `q3-profile`, commit `f161175`, the
  Phase 26 engine; note 1) and `p27-q3check-1` (suite `analytics`, commit `0766432`; note 2).
- **Host:** GCE `c3-standard-4-lssd` Spot, us-central1-a, Intel Xeon Platinum 8481C, through
  the bench gateway. Every run's status is `ok`; no command failed (no `failures.txt`); no run
  was preempted. Raw outputs: [`raw/p27-p2-1`](../../experiments/raw/p27-p2-1), [`raw/p27-p2-2`](../../experiments/raw/p27-p2-2),
  [`raw/p27-p2-3`](../../experiments/raw/p27-p2-3).
- **Kernel:** `6.1.0-56-cloud-amd64` in all five Phase 27 runs, as in `p25b-post` and
  `p26-post` (`host.txt`). Decision 13's control run is not needed.
- **Criterion 6** is read from `p26-post-1..3` at `5aa44c4` (decision 17; note 3): 27a/2
  changed only `colscan.rs` and the decode and check code of `encoding.rs` under the engine
  crates. `p2-wa` was not launched.
- **Statistics:** "median" is the median of the three runs; ratio gates are taken within a run,
  then the median (decision 3). RizzDB warm is the bench's median of 5 warm runs; DuckDB warm is
  the median of the three rounds of `== warm threads=1 (3 rounds)` (decision 6).

## Headline

| P2 | Gate | Runs 1, 2, 3 | Median | Met |
| --- | --- | --- | --- | --- |
| 1 | commits/s ≥ 72 | 1 357, 1 314, 1 341 | **1 341** | yes |
| 1 | half-load checkout p99 (from the scheduled start) ≤ 10 ms | 4.544, 4.514, 4.511 ms | **4.514 ms** | yes |
| 1 | half-load valid: achieved ops/s 50 % ± 5 % of the same run's closed loop | 51.0, 51.1, 51.0 % | | yes, every run |
| 1 | fsync honest: every `commit-disk` `valid: true` | 4 of 4 per run | | yes, every run |
| 2 | W = 16 ÷ W = 1, preallocated, NVMe ≥ 4 × | 4.47, 4.35, 4.62 | **4.47 ×** | yes |
| 2 | the same on pd ≥ 4 × | 7.52, 6.50, 6.79 | **6.79 ×** | yes |
| 2 | every run: `over_100ms` 0, max commit < 100 ms | max 38.6, 36.0, 38.6 ms | | yes, every run |
| 3 | facet p99 ≤ 338 ms, median and every run | 14.643, 14.572, 14.770 ms | **14.643 ms** | yes |
| 3 | 0 `NotCovered`; dirty inserts of brand … material 0 | 0; `[0,0,0,0,0,2640,339]`, `[…,2570,331]`, `[…,2616,337]` | | yes, every run |
| 4 | 10 M: Q2 ÷ DuckDB (1 thread) ≤ 3 × | 2.74, 2.77, 2.86 | **2.77 ×** | yes |
| 4 | 10 M: Q3 ÷ DuckDB ≤ 3 × | 2.37, 2.38, 2.37 | **2.37 ×** | yes |
| 4 | 50 M: Q2 ÷ DuckDB ≤ 3 × | 2.86, 2.80, 2.84 | **2.84 ×** | yes |
| 4 | 50 M: Q3 ÷ DuckDB ≤ 3 × | 2.43, 2.43, 2.44 | **2.43 ×** | yes |
| 4 | results equal DuckDB's (10 M and 50 M) | equal ×6 | | yes, every run |
| 6 | median `r` of `wa-eq-100` ≤ 10 (`p26-post-1..3`, decision 17) | 4.444, 4.159, 4.159 | **4.159** | yes |
| 6 | `wa-eq-100` ÷ `wa-eq` medians of `r` in [0.833, 1.2] | 4.159 ÷ 4.161 | **0.9995** | yes |
| 6 | equal work (600 000 commits, `[100, 6000]`) | every run | | yes |
| 7 (P1 4) | p99.9 hold ≤ 1 ms, every class but `Commit` (worst class) | reference 128, 128, 128 µs; LSM 64, 64, 64 µs | 128 / 64 µs | yes |
| 7 (P1 4) | `commit()` p99 ≤ 5 ms | reference 75.9, 104.9, 88.1 µs; LSM 85.8, 108.6, 91.2 µs | **88.1 / 91.2 µs** | yes |
| 7 (P1 6) | `loaded.builds` 0, `loaded.rebuilt` [], ratio ≤ 0.5 | LSM 0.029, 0.028, 0.029; column 0.015 ×3 | | yes, every run |
| 7 (P1 8) | 0 divergences, no maintenance panic | 0 of 1 026, 986, 940 observations; 0 panics | | yes, every run |
| 7 (P1 2) | `ltm` verdict `within bounds` (LSM and column) | ×6 | | yes, every run (proxy, decision 16) |
| **13** | 27a/2 no regression: GCP Q1, Q2 ≤ 1.1 × `p27-profile-1` standard build (60.0 / 100.3 ms) | Q1 58.29, 59.64, 58.43; Q2 98.49, 99.71, 100.25 ms | Q1 58.43 (0.974 ×), Q2 99.71 (0.994 ×) | yes (confirmed) |

**Every GCP-measured P2 gate is met in its decision-grade form, with no miss.** Criterion 5 and
criterion 7's local parts are recorded in the spec (27b/2). The P2 verdicts, with their
narrowings and proxies, are in [p2-findings.md](p2-findings.md).

## Criterion 1 — e-shop throughput and checkout latency at half load

Phase 18's protocol, unchanged (decision 7): the closed loop (`eshop-nvme`, 120 s, 8 clients),
then a paced run at half its ops/s (`eshop-half-nvme`), analytics unpaced, latency from the
scheduled start, no executor and no preallocation.

| Run | Closed loop commits/s | ops/s | Rate used | Achieved | % of closed loop | Checkout p99 (scheduled) | Service p99 | Checkout max |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | 1 357 | 3 716 | 1 858 | 1 896 | 51.0 % | 4.544 ms | 2.330 ms | 184.6 ms |
| 2 | 1 314 | 3 600 | 1 800 | 1 838 | 51.1 % | 4.514 ms | 2.679 ms | 192.9 ms |
| 3 | 1 341 | 3 674 | 1 837 | 1 875 | 51.0 % | 4.511 ms | 2.191 ms | 179.3 ms |

- Phase 18's figure was 884 ms; the target ≤ 10 ms is met with a 2.2 × margin. The rate used is
  in each run's `eshop-half-rate.txt`.
- **Anomaly, reported:** checkout's p99.9 is 86.1, 38.1 and 87.4 ms and its maximum 184.6,
  192.9 and 179.3 ms, while p99 is ≈ 4.5 ms. The service-time maximum equals the scheduled one
  (run 1: 184.57 ms), so the tail is in the operation itself, not in queueing behind the
  schedule. Checkout also retries (97, 120, 87 operations retried; 40, 54, 39 aborted) and skips
  out-of-stock carts (5 408, 5 175, 5 316). The gate is the p99 (Phase 18); the tail above
  p99.9 is not explained by this run and goes to the findings as an open observation, not a
  miss.

## Criterion 2 — group commit

fio's fdatasync p50 per run (`fio-gate.txt`): NVMe 75 µs (fresh and overwrite); pd 856 µs fresh,
272 µs overwrite in run 1. `commit-disk --preallocate` is gated against the overwrite job
(decision 8).

| Configuration | NVMe W16/W1 | pd W16/W1 |
| --- | --- | --- |
| preallocated (gated) | 4.47, 4.35, 4.62 → **4.47 ×** | 7.52, 6.50, 6.79 → **6.79 ×** |
| without preallocation (reported) | 5.78, 6.74, 7.81 → 6.74 × | 7.96, 8.65, 8.37 → 8.37 × |

Every run is `valid: true`, `over_100ms` 0, max commit 38.6 / 36.0 / 38.6 ms. NVMe preallocated
is the closest gate of P2 (4.35 × in run 2; Phase 20: 4.74 ×).

## Criterion 4 — analytics against DuckDB 1.1.3, one thread

| Size | Run | RizzDB Q1 / Q2 / Q3 ms | DuckDB Q1 / Q2 / Q3 ms | Q2 × | Q3 × |
| --- | --- | --- | --- | --- | --- |
| 10 M | 1 | 58.3 / 98.5 / 75.7 | 9 / 36 / 32 | 2.74 | 2.37 |
| 10 M | 2 | 59.6 / 99.7 / 76.0 | 10 / 36 / 32 | 2.77 | 2.38 |
| 10 M | 3 | 58.4 / 100.3 / 75.7 | 10 / 35 / 32 | 2.86 | 2.37 |
| 50 M | 1 | 299.5 / 501.0 / 386.1 | 49 / 175 / 159 | 2.86 | 2.43 |
| 50 M | 2 | 300.7 / 500.5 / 387.0 | 49 / 179 / 159 | 2.80 | 2.43 |
| 50 M | 3 | 301.1 / 499.7 / 387.3 | 48 / 176 / 159 | 2.84 | 2.44 |

Results equal DuckDB's in all six crosschecks (`crosscheck.txt`, `crosscheck-50m.txt`).

**DuckDB's resolution (decision 6, reported only).** DuckDB prints whole milliseconds, so each
ratio has a band RizzDB ÷ (d ± 0.5 ms). The widest bands are at 10 M, where d is smallest: Q2's
median run (2) is 2.73–2.81 ×, Q2's worst run (3, d = 35) is 2.82–2.91 ×, Q3 is 2.33–2.41 × in
every run. At 50 M the bands are under ± 0.01 ×. Every band is below 3 ×.

| Size | DuckDB user + sys, median of the 3 rounds (ms) Q1 / Q2 / Q3 | Mean of the 5 extra rounds (ms) Q1 / Q2 / Q3 |
| --- | --- | --- |
| 10 M | 9.8 / 35.4–36.3 / 31.6–31.9 | 12.6–13.6 / 36.4–37.2 / 32.4–33.4 |
| 50 M | 48.2–48.5 / 174.7–179.0 / 159.0–159.8 | 71.4–71.6 / 180.2–181.6 / 162.4–163.6 |

DuckDB's CPU time matches its wall time on Q2 and Q3, so its figures are single-thread compute.
The extra rounds' means are ≈ 1–5 % slower than the gated medians on Q2 and Q3 (their first
round includes a slower Q1), so the gated reading is the stricter one for RizzDB.

**Q3 after 27a/2.** Q3 is 2.37 × at 10 M against 3.14 × in `p25b-post-1..3` and 3.16 × in
`p27-profile-1`; 27a/1's prediction was 2.40 × and `p27-q3check-1` measured 2.41 × (notes 1, 2).
At 50 M, 2.43 × against 3.20 × (`p25-analytics-50m-2`).

## Criterion 6 — write amplification (from `p26-post-1..3`, decision 17)

Read from [phase-26-results.md](phase-26-results.md#headline): median `r` of `wa-eq-100` 4.159
(4.444, 4.159, 4.159), ratio to `wa-eq`'s median 0.9995, equal work in every run. Reported next
to it (row 38): `wa-lsm-100` (600 s, P1's protocol) writes 15.47 × its WAL with debt (15.44,
15.47, 15.47) and 1.37 × in its window ([phase-26-results.md](phase-26-results.md)). The engine
code these runs exercise (the write, checkpoint, compaction and `gc()` paths) is unchanged since
`5aa44c4`.

## Criterion 7 — the P1 criteria on the GCP host

- **P1 4, latency** (`SimVfs`, 60 s). Worst non-`Commit` hold p99.9: `Authority` 128 µs
  (reference) and 64 µs (LSM, `--representations index`) in every run. `commit()` p99 median
  88.1 µs (reference) and 91.2 µs (LSM), against ≤ 5 ms; P1 measured 158 / 219 µs.
- **P1 6, recovery** (`--rows 1000000`). LSM: loaded 43.1–43.4 ms, forced rebuild 1.52 s, ratio
  0.028–0.029. Column: loaded 42.8–43.0 ms, rebuild 2.78–2.79 s, ratio 0.015. `rebuilt` [] and
  `builds` 0 in every run.
- **P1 8, correctness** (600 s). 1 026, 986 and 940 observations checked by the shadow oracle,
  0 divergences, 0 maintenance panics.
- **P1 2, larger than memory** (`rizzdb-memory larger-than-memory --budget-mib 64 --seconds
  300`, NVMe; decision 16's proxy for "order tables with secondary indexes"). Verdict `within
  bounds` and full verification in all six runs. Heap: 0 violations of 352, 355, 354 samples
  (LSM, `--representations --ordered`) and of 432, 686, 743 (column, `--ordered`). Metadata
  maximum 9.27–9.29 MiB (LSM) and 7.70–7.73 MiB (column) under the 16 MiB bound. This is the
  first gateway run of the column variant.

## Spend (exit 5)

| Run | `run.log` start → `finished` | Machine-h |
| --- | --- | --- |
| `p27-profile-1` | 4.7 min | 0.08 |
| `p27-q3check-1` | 2.8 min | 0.05 |
| `p27-p2-1`, `-2`, `-3` | 52.4, 52.6, 52.9 min | 2.63 |
| **Total** (boots and teardown not included) | 165.4 min | **≈ 2.76** |

With ≈ 3–5 min of boot and teardown per launch (5 launches), ≈ 3.1 machine-hours. That is
≈ $0.25–0.28 at the Spot rate, ≈ $0.40–0.47 at the billing-derived Compute rate and **≈ $0.81
all-in** ($0.26/h), against the run plan's $0.94 without `p2-wa` and the phase cap of $4.0. No
contingency repeat and no `p2-wa` run were made. P2's all-in estimate after Phase 27 is
**≈ $6.7–10.8**, under the user's ≈ $20.

**Billing** (the user, 2026-11-25; decision log row 47): the November 2026 report shows
127.50 Kč in all (Compute Engine 118.37, Networking 7.42, Cloud Storage 1.03, Cloud Run 0.57,
Artifact Registry 0.11; 0 savings), ≈ $5.6. It holds every P2 gateway run, so P2's GCP spend
through Phase 27 is ≈ $5.6, below the estimate above ([brief](../p2-review-brief.md#spend)).
