# Phase 14 results

Final measurements of Phase 14 ([spec](../phases/phase-14-persisted-representations.md), work
item 9): every measured exit criterion three times, from copies of the release binaries of
commit `01029be` (2026-11-13, 21:52–23:01 UTC), one run at a time. Item 7's first measurements
and their comparison with the spec's estimates are in the spec's implementation notes (item 7);
the crash campaign (criterion 5) is item 8's.

**Machine:** 4 cores (x86_64), 15 GB RAM, Linux 6.18 in a cloud VM. No build ran during the
timed runs. Release profile.

## Summary

| Criterion | Target | Measured (3 runs) | Estimate | Verdict |
| --- | --- | --- | --- | --- |
| 3: loaded recovery vs forced rebuild (1 M rows, LSM, `SimVfs`) | loaded ≤ 0.5 × rebuild | 93–103 ms vs 2.52–2.93 s, **ratio 0.034–0.037** | ≤ 0.15 s, 1–4 s, ≤ 0.15 | **Met** |
| 3: large-D run (100 000 category updates under a held snapshot; no target) | — | 95 224 rows settled in 0.88 s; loaded 1.02 s vs 2.80 s, ratio 0.36 | — | Reported |
| 6: 4× run with a projection and an index (64 MiB budget, `StdVfs`, seeds 1–3) | heap ≤ 160 MiB at every sample | max **120.4–125.7 MiB** (workload); 0 of 395–411 samples above | ≈ 126 MiB worst point | **Met** |
| 7: write amplification, 600 s, `--l0-phase` 1–3 | debt-inclusive ≤ 10 × WAL-only | **6.04× / 5.98× / 6.05×** | ≈ 5.9–6.0× | **Met** |
| 8: latency, 60 s, three runs | p99.9 hold ≤ 1 ms (all but `Commit`); single-row `commit()` p99 ≤ 5 ms | p99.9 holds ≤ 128 µs; `commit()` p99 **148–244 µs** | unchanged from 13b (648–679 µs) | **Met** |
| 9: 10-minute correctness run | 0 divergences | **0** of 769 shadow-oracle observations | — | **Met** |

## Criterion 3: recovery loads representations

`rizzdb-experiment recovery --storage lsm --rows 1000000 --runs 3` (seeds 1–3): the L1 table
with its projection `(id, category, value)` and index on `category`, closed after
`checkpoint_flushing()`, opened twice from the same durable state.

| Run | Loaded: open → both cover | Load (bytes read) | Rebuilt (`load_representations = false`) | Ratio |
| --- | --- | --- | --- | --- |
| 1 | 100.7 ms | 64.0 ms (8.94 MB) | 2.926 s | 0.034 |
| 2 | 93.1 ms | 58.9 ms | 2.515 s | 0.037 |
| 3 | 103.4 ms | 64.4 ms | 2.905 s | 0.036 |

Every loaded open attached both representations with no build (asserted). The large-D run
(`--dirty-updates 100000`, one run): the index file's dirty set holds 95 224 rows, settled by the
ordered-scan path in 0.88 s (≈ 9 µs per row); load 126 ms (9.21 MB); loaded 1.019 s against
2.798 s rebuilt.

## Criterion 6: data 4× the memory budget with a projection and an index

`rizzdb-memory larger-than-memory --budget-mib 64 --seconds 300 --representations --seed S`:
1 186 000 rows (268.7 MB live encoded), the projection `big_p (k, ver)` and the index
`big_ver (ver)` built after the load, then 300 s at 2 000 commits/s with three readers.

| Seed | Heap max (MiB): load / build / workload / reopen / verification | Representations (MiB): build / workload / verification | Commits | Third reader: range scans / lookups / rows | Reopen | Verification of the representations |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | 20.4 / 63.2 / **125.7** / 42.1 / 97.7 | 10.2 / 22.8 / 15.6 | 599 998 | 14 399 / 14 234 / 4.88 M | 0.66 s, both loaded, 0 builds | 1 213 646 rows, 8 values, 0.71 s |
| 2 | 20.8 / 63.2 / **120.4** / 39.5 / 62.1 | 10.2 / 22.7 / 15.6 | 599 999 | 13 836 / 13 919 / 4.85 M | 0.83 s, both loaded, 0 builds | 1 212 801 rows, 7 values, 0.64 s |
| 3 | 20.3 / 63.2 / **124.3** / 36.8 / 54.9 | 10.2 / 22.8 / 15.6 | 599 999 | 13 579 / 13 354 / 5.11 M | 0.74 s, both loaded, 0 builds | 1 212 091 rows, 7 values, 0.65 s |

Ceiling 160 MiB (`budget + 96 MiB`); 0 samples above it in every run. The build stage's 63.2
MiB includes the block cache that the builds' full scans fill (32.0 MiB; decision log row 2).
The verification maximum varies with the seed (54.9–97.7 MiB): its index pass holds a whole
value's row ids (the `ver = 1` value, ≈ 70 % of the rows; review log of item 7, L6). Every read
of the workload and every row of the verification matched the digest.

## Criterion 7: write amplification with persisted representations

`rizzdb-experiment latency --seconds 600 --storage lsm --l0-phase K` (the L1 workload, 977
commits/s, 10-s harness checkpoints):

| K | WAL / logical | (WAL + files + manifests) / logical | Debt-inclusive | × WAL-only | Representation files, window (segment + index) | With the debt step |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | 2.338 | 11.47 | 14.13 | **6.04×** | 7.26 + 2.29 MB | 14.69 + 4.65 MB |
| 2 | 2.338 | 11.27 | 13.98 | **5.98×** | 7.26 + 2.29 MB | 14.69 + 4.65 MB |
| 3 | 2.339 | 11.63 | 14.16 | **6.05×** | 7.26 + 2.29 MB | 14.69 + 4.65 MB |

13b measured 5.55× / 5.64× / 5.71× at the same start points; the persisted representations add
≈ 0.34–0.49 WAL-only units (estimate ≈ 0.31): one rewrite of each file in the window and one in
the debt step, as estimated (`F_p` ≈ 7 MB, `F_i` ≈ 2 MB).

## Criterion 8: lock holds and latency

`rizzdb-experiment latency --seconds 60 --storage lsm`, three runs:

| Run | Single-row `commit()` p50 / p99 / p99.9 | p99.9 hold: Store / Authority / Projection / Index / Registry / Subscription / Lsm | `Commit` p99.9 |
| --- | --- | --- | --- |
| 1 | 43.9 µs / 243.5 µs / 1.13 ms | 64 / 128 / 4 / 2 / 32 / 16 / 4 µs | 2.05 ms |
| 2 | 46.0 µs / 209.8 µs / 0.99 ms | 64 / 64 / 1 / 1 / 32 / 8 / 2 µs | 2.05 ms |
| 3 | 41.0 µs / 148.1 µs / 0.57 ms | 32 / 64 / 1 / 1 / 32 / 16 / 2 µs | 2.05 ms |

Holds are log2 bucket upper bounds. `Commit` is excluded by the criterion (as in 13b).

## Criterion 9: correctness run

`rizzdb-experiment correctness --seconds 600` (1 M rows, LSM tables, thread executor, 2 000
commits/s): setup 18.1 s, run 605 s, 769 shadow-oracle observations, **0 divergences**, no
maintenance panic. The full definition of done and `RIZZDB_LSM_TINY=1` passed at `01029be`
(780/780 tests each).
