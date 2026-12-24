# Phase 7 results

Measurements of the first end-to-end experiment ([Phase 7 spec](../phases/phase-7-experiment.md)),
2026-11-01. Each figure names the run it comes from. Machine: 10 cores (aarch64, 16 KiB pages),
15 GB RAM. All data lives in memory under `SimVfs`, so `fsync` is a memory copy and commit
throughput is not interpreted (ADR-0003). Measurement runs use the `release` profile; the
correctness runs use `release-checked` (opt-level 3, debug assertions).

Harness commit for the measurements: a7a3da8 (after the Phase 7 code review). The one-hour
correctness run used 1251b82, before the review added the automatic-path check (see run C2).

## Verdicts

| # | Hypothesis | Threshold (fixed before measuring) | Phase 7 result | Phase 7b re-run | Phase 7c re-run | Phase 12 re-run | Verdict (current) |
| --- | --- | --- | --- | --- | --- | --- | --- |
| V1 | Column scan ≥ 5× row scan with ≤ 5 % delta | ≥ 5× at 0 %, 1 %, 5 % | 0.67×, 0.61×, 0.62× | 7.57×, 6.43×, 4.62× | 7.80×, 6.60×, 5.56× | not re-run | **Confirmed** (after 7c) |
| V2 | p99 lag ≤ 100 ms at 10 000 updated rows/s | projection and index, sustained | 8.3 ms / 1.9 ms, sustained | not re-run | 6.6 ms / 4.6 ms, sustained | not re-run | **Confirmed** |
| V3 | Index ≥ 10× column at ≤ 1 % selectivity | every category ≤ 1 % | 20.5×, 37.6×, 150.7× (lookup) | 1.4×, 2.5×, 20.1× (lookup) | 8.2×, 12.2×, 55.4× (lookup); 51×, 89×, 214× (count) | 13.5×, 28.2×, 133.8× (lookup); 55×, 98×, 308× (count) | **Confirmed** (after Phase 12; excludes client row assembly, with `to_rows()` 7.4× at 0.97 %) |
| V4 | Projection + index memory ≤ 2× row store | ≤ 2.0 | 1.091 | not re-run | 1.069 | not re-run | **Confirmed** |

The Phase 7b re-run ([spec](../phases/phase-7b-column-execution.md), commits a719b96, c3879d8)
changed the column path and the shared grouping; the Phase 7c re-run
([spec](../phases/phase-7c-columnar-delta-and-exact-index.md), commits 425f1f9, 02985a1,
846e95f) made the delta columnar and index answers exact. Their figures are in
[Phase 7b re-run](#phase-7b-re-run) and [Phase 7c re-run](#phase-7c-re-run). The Phase 12
re-run ([spec](../phases/phase-12-columnar-results.md)) made query results columnar and re-ran
V3 only, against a same-session baseline: [Phase 12 re-run](#phase-12-re-run). A bisect of
the Phase 8–11 slowdown it found and the two fixes are in
[Post-Phase-12 fix (bisect)](#post-phase-12-fix-bisect). The Phase 7 sections below are kept
as measured.

## Correctness (exit criteria 1–3)

### C1: one-hour correctness run

`rizzdb-experiment correctness --rows 1000000 --seconds 3600 --commit-rate 2000`, 4 writers
(paced, 2 000 commits/s in total), 4 readers, GC 100 ms, compaction 5 s, index rebuild 60 s,
checkpoint 30 s.

| Figure | Value |
| --- | --- |
| Setup (1M rows in 1 000-row commits, projection + index built, compacted) | 25.9 s |
| Duration achieved | 3 602 s (spec: ≥ 1 h; plan: multi-hour) |
| Commits / rows written | 6 774 552 / 25 199 444 (1 881 commits/s) |
| Write conflicts | 97 |
| Observations checked by the shadow oracle (historical) | 17 719 (3 520) |
| **Divergences** | **0** (oracle and forced paths vs row path) |
| Index rebuilds / compactions / checkpoints | 58 / 550 / 111 |
| Index false-positive rate (candidates rejected by recheck) | 0.33 % (1 309 345 / 392 458 813) |
| Forced column executions not covered | 8.9 % (640 / 7 207) |
| Forced index executions not covered | 16.4 % (881 / 5 363) |
| Maintenance panics | 0 |
| Peak RSS | 8.9 GB (growing 2.7 → 7.5 GB; see M1) |

### C2: ten-minute run with the automatic path

Same configuration, 600 s, after the code review added the unforced query to every check.

| Figure | Value |
| --- | --- |
| Commits / rows written | 1 168 050 / 5 215 067 (1 942 commits/s) |
| Observations checked | 4 210, **0 divergences** |
| Automatic-path executions equal to the row path | 1 738, of which 125 (7.2 %) fell back to the row store |
| Forced column / index not covered | 6.4 % / 15.9 % |
| Index false-positive rate | 0.49 % |
| Peak RSS | 3.95 GB |

### C3: crash loop and recovery

| Run | Result |
| --- | --- |
| `crash --rows 20000 --iterations 20 --seed 1` | 20 / 20 recoveries correct: 18 at `A`, 2 at `A + 1`; 20 unknown commit outcomes, 10 321 acknowledged commits, 32 checkpoints before halts; after each recovery, contents by key, column-path COUNT and SUM per category and every category's index lookup key set equal the model; 2.5 s |
| `recovery` (1M rows, checkpoint, 10 000 update commits, crash) | checkpoint 48.7 ms; durable bytes 69.7 MB; `Engine::open` (checkpoint load, WAL replay, re-persist) 836 ms; projection + index rebuild (one maintenance round) 586 ms |

## Hypotheses

### V1: column vs row scan

`rizzdb-experiment v1`: `SUM(value) GROUP BY category`, quiescent, pinned snapshot, 2 warm-up
pairs then 9 interleaved row/column pairs, medians; delta rows verified with the accessor.

| Delta | Delta rows | Row path | Column path | Speedup |
| --- | --- | --- | --- | --- |
| 0 % | 0 | 151.5 ms | 225.6 ms | 0.67× |
| 1 % | 10 000 | 156.5 ms | 255.4 ms | 0.61× |
| 5 % | 50 000 | 167.2 ms | 271.6 ms | 0.62× |
| 20 % (reported only) | 200 000 | 195.1 ms | 309.2 ms | 0.63× |

Micro-measurement (reported only): decoding the 1M-row segment value by value and summing per
group directly on the `rizzdb-column` API takes 75.2 ms, a third of the column path. The cause
is in [findings F1](phase-7-findings.md#f1-the-column-path-materializes-rows). The first
measurement (before the review fixes, same code path) gave 0.66× / 0.60× / 0.61× / 0.64×.

### V2: maintenance lag

`rizzdb-experiment v2 --seconds 30 --rate 10000`: 100-row update commits paced at 100/s, lag
sampled every 10 ms, GC every 100 ms; each window starts after the previous backlog drained.
Sustained = ≥ 95 % of the target rate, no disconnect, fitted lag growth over the window
≤ 10 ms.

| Window | Achieved rows/s | Projection lag p50 / p99 / max | Index lag p50 / p99 / max | Growth (proj., index) | Sustained |
| --- | --- | --- | --- | --- | --- |
| pump only | 10 000 | 0 / 8.3 / 12.8 ms | 0 / 1.9 / 13.4 ms | +0.10 / +0.09 ms | yes |
| + compaction every 10 s (reported only) | 10 000 | 0 / 99.2 / 188.2 ms | 0 / 99.2 / 188.2 ms | −0.06 / −0.06 ms | yes |

With compaction, the index lags exactly like the projection: one maintenance round builds the
segment before it pumps the index ([F4](phase-7-findings.md#f4-one-maintenance-round-serializes-representations)).

### V3: index vs column

`rizzdb-experiment v3`: `category = c` selecting `id, category, value`, and `COUNT(*)`, same
timing method as V1.

| Category | Selectivity | Lookup: index / column | Speedup | Count: index / column | Speedup |
| --- | --- | --- | --- | --- | --- |
| c0002 | 5.357 % | 26.5 / 141.6 ms | 5.3× | 27.6 / 140.5 ms | 5.1× |
| c0013 | 0.972 % | 6.52 / 133.8 ms | 20.5× | 7.90 / 133.3 ms | 16.9× |
| c0025 | 0.504 % | 3.56 / 134.1 ms | 37.6× | 4.46 / 133.2 ms | 29.9× |
| c0116 | 0.100 % | 0.88 / 132.6 ms | 150.7× | 0.99 / 131.8 ms | 133.5× |

### V4: memory

`rizzdb-memory --rows 1000000`: live heap from a counting allocator, minus the `SimVfs`
buffers' heap capacity, after the load (checkpointed, `gc`), after the projection is built and
compacted, after the index is built.

| Component | Bytes | Per row |
| --- | --- | --- |
| Row store (versions, key index, `DurableState` mirror, catalog) | 747 843 022 | 747 B |
| Projection (`id, category, value` segment + delta) | 65 099 589 | 65 B |
| Index (`category` bitmaps) | 3 237 770 | 3.2 B |
| Total / row store | | **1.091** |
| `SimVfs` (checkpoint, not counted above) | 137 421 912 | |

## Measurements

### L1: latency run

`rizzdb-experiment latency --seconds 60`: 2 writers paced at 1 000 commits/s in total
(single-row inserts 20 %, deletes 10 %, updates 70 %), 2 readers (70 % point reads, 20 %
forced-index facet counts on Zipf-sampled categories, 10 % forced-column aggregates), GC and
delta sampling every 100 ms, version count every 1 s, compaction and checkpoint every 10 s.
Latencies are timed from the intended start for writers; p50 / p95 / p99.

| Operation | p50 | p95 | p99 | Count |
| --- | --- | --- | --- | --- |
| Point read | 1.7 µs | 3.4 µs | 7.1 µs | 19 399 |
| Write transaction (from intended start) | 0.76 ms | 154.7 ms | 208.1 ms | 60 021 |
| Index facet count (Zipf category) | 40.6 ms | 291.3 ms | 349.4 ms | 231 answered, 5 219 not covered |
| Column aggregate scan (1 000 groups) | 387.7 ms | 615.2 ms | 774.9 ms | 192 answered, 2 709 not covered |
| Checkpoint (1M rows) | 76.3 ms | 77.6 ms | 77.6 ms | 5 |
| Version count sample (store read lock held) | 23.2 ms | 23.8 ms | 47.6 ms | 40 |

Refusals (`NotCovered`) return in microseconds and the readers retry at once, so their count
measures attempts, not time; a fresh snapshot is almost never covered under this load
([F5](phase-7-findings.md#f5-fresh-snapshots-are-rarely-covered)). The first measurement,
before the version count was moved to 1 s, gave the same write p95 / p99 (154.3 / 193.8 ms),
so the harness's own lock use is not the cause ([F3](phase-7-findings.md#f3-long-readers-and-maintenance-stall-commits-inferred)).

| Figure | Value |
| --- | --- |
| Commits/s achieved | 992 |
| Snapshot pin duration p50 / p99 | 1.7 µs / 197.9 ms |
| Projection delta backlog max / p99 | 10 409 / 10 100 rows |
| Row-store versions max / p99 | 1 007 162 / 1 006 967 (about 1.0 per live row) |
| Write amplification, WAL only | 2.32 |
| Write amplification, WAL + checkpoint + manifest (checkpoint every 10 s) | 134 |
| Compaction throughput / mean build duration | 1.90 M rows/s / 529 ms |

Logical bytes are the encoded row size for puts and 8 bytes for deletes. The one-hour run's
compaction figures: 550 compactions, 1.67 M rows/s, 1.23 s mean build (with four readers and
four writers competing).

### M1: memory over time

| Run | Live heap | RSS |
| --- | --- | --- |
| `rizzdb-memory --workload 600` (correctness workload, 1M rows, counting allocator) | 1.04 GB after setup, then 1.2–1.8 GB, no trend over 10 min; `SimVfs` 153–166 MiB | — |
| C1 (one hour) | — | 2.7 GB at 60 s, 5.2 GB at 30 min, 7.5 GB at 59 min, 8.9 GB peak |

Live heap is flat while RSS grows, so the growth is allocator retention (glibc arenas under
eight worker threads plus maintenance), not an engine leak.

## Phase 7b re-run

Same machine and methods, harness commit c3879d8, `release` profile. The column path now
decodes encoded segment blocks into typed batch columns (text as dictionary codes), merges
delta and own-write rows in one pass, decodes only the needed columns, and groups on typed
keys; the row path shares the new grouping and batch construction, so both sides changed.

### V1 (re-run)

| Delta | Delta rows | Row path (Phase 7) | Row path | Column path | Speedup (same build) |
| --- | --- | --- | --- | --- | --- |
| 0 % | 0 | 151.5 ms | 91.0 ms | 12.0 ms | 7.57× |
| 1 % | 10 000 | 156.5 ms | 91.7 ms | 14.3 ms | 6.43× |
| 5 % | 50 000 | 167.2 ms | 95.6 ms | 20.7 ms | **4.62×** |
| 20 % (reported only) | 200 000 | 195.1 ms | 108.6 ms | 40.7 ms | 2.66× |

Micro-measurements (reported only): the Phase 7 method (a `Value` per cell) 73.4 ms; the typed
method (decode blocks, sum per dictionary code) 8.0 ms. The column path at 0 % delta is 1.5×
the typed micro-measurement (exit criterion 1's proxy: ≤ 2×). Each changed row costs about
170 ns on the column path ((20.7 − 12.0) ms / 50 000): the delta store keeps versions as
`Vec<Value>`, so those rows are merged value by value
([F9](phase-7-findings.md#f9-the-delta-store-is-row-shaped)).

**Verdict: falsified**, narrowly: ≥ 5× holds at 0 % and 1 % but not at 5 %. Against the Phase 7
row path (the path as it was), the column path is 12.6× / 11.0× / 8.1× faster.

### V3 (re-run)

| Category | Selectivity | Lookup: index / column | Speedup | Count: index / column | Speedup |
| --- | --- | --- | --- | --- | --- |
| c0002 | 5.357 % | 24.0 / 10.2 ms | 0.4× | 20.7 / 5.5 ms | 0.3× |
| c0013 | 0.972 % | 5.31 / 7.26 ms | 1.4× | 5.44 / 4.83 ms | 0.9× |
| c0025 | 0.504 % | 2.62 / 6.57 ms | 2.5× | 1.94 / 3.96 ms | 2.0× |
| c0116 | 0.100 % | 0.29 / 5.72 ms | 20.1× | 0.23 / 3.65 ms | 15.9× |

**Verdict: falsified** at 0.5 % and 1 %. The column scan with a code-interval filter now reads
1M rows in 4–7 ms, while the index path still rechecks every candidate against the row store
and materializes it ([F2](phase-7-findings.md#f2-index-wins-are-bounded-by-row-materialization)).
The Phase 7 confirmation measured the index against the slow column path.

### C2 (re-run)

Ten minutes, the C2 configuration, `release-checked`, commit a719b96 (the review fixes in
c3879d8 change hashing, equality and visibility of `Dict::extra`, not results): 1 167 576
commits, **6 806 observations checked, 0 divergences** (more than Phase 7's 4 210, as column
and automatic-path queries are faster), forced column / index not covered 10.9 % / 12.5 %,
automatic path fell back to the row store in 256 of 2 821 executions (9.1 %), peak RSS 3.4 GB.

## Phase 7c re-run

Same machine and methods, harness commit 846e95f, `release` profile. Changes: the delta store
keeps values in typed columns (text as codes over the segment's dictionary); the index keeps
a dirty set and answers clean candidates without the row store; index scans return a batch
fetched from a covering projection; facet counts use cardinalities; the planner drops the
`=` conjunct an exact index scan answered; segment insertion points try an interpolation
probe first.

### V1 (7c)

| Delta | Delta rows | Row path | Column path | Speedup |
| --- | --- | --- | --- | --- |
| 0 % | 0 | 92.4 ms | 11.8 ms | 7.80× |
| 1 % | 10 000 | 91.0 ms | 13.8 ms | 6.60× |
| 5 % | 50 000 | 97.5 ms | 17.5 ms | **5.56×** |
| 20 % (reported only) | 200 000 | 107.2 ms | 23.7 ms | 4.52× |

Each changed row now costs about 115 ns ((17.5 − 11.8) ms / 50 000; 170 ns in 7b).
Micro-measurements: 76.9 ms (values), 8.0 ms (typed). **Verdict: confirmed.**

### V3 (7c)

| Category | Selectivity | Lookup: index / column | Speedup | Count: index / column | Speedup |
| --- | --- | --- | --- | --- | --- |
| c0002 | 5.357 % | 4.29 / 10.41 ms | 2.4× | 0.36 / 5.11 ms | 14.2× |
| c0013 | 0.972 % | 0.82 / 6.73 ms | **8.2×** | 0.081 / 4.13 ms | 51.2× |
| c0025 | 0.504 % | 0.52 / 6.37 ms | 12.2× | 0.043 / 3.83 ms | 88.7× |
| c0116 | 0.100 % | 0.10 / 5.74 ms | 55.4× | 0.018 / 3.78 ms | 214.1× |

1 664 016 candidates, 0 rechecked (the table is quiescent and collected, so the dirty set is
empty: the best case); all 48 lookups fetched from the projection. The count reads no column
(the index answers its only conjunct). The lookup at 1 % spends most of its 0.82 ms
fetching and materializing 9 700 result rows of three values, which the column path pays
too.

**Verdict: falsified narrowly** under the Phase 7 rule (lookup ≥ 10× at every category ≤ 1 %):
8.2× at 0.97 %; confirmed at 0.5 % and 0.1 %, and for every count.

Reported only, the ~1 % category after 5 % of rows were updated and pumped:

| State | Index / column | Speedup | Rechecked / candidates |
| --- | --- | --- | --- |
| dirty set non-empty | 2.66 / 11.33 ms | 4.3× | 5 203 / 106 898 |
| after GC (dirty set empty) | 3.13 / 12.41 ms | 4.0× | 0 / 106 898 |

With 50 000 delta rows, the projection fetch looks up each result row in the delta's
`BTreeMap`, and the column scan merges the delta; both slow down, the index more.

### V2 and V4 (7c)

| Run | Result |
| --- | --- |
| V2 pump only | 10 000 rows/s achieved; projection p99 6.6 ms, index p99 4.6 ms; sustained: **confirmed** |
| V2 + compaction every 10 s (reported only) | p99 122–146 ms projection, 144–178 ms index over three runs (Phase 7: 94–150 ms over two); above 100 ms as before ([F4](phase-7-findings.md#f4-one-maintenance-round-serializes-representations)) |
| V4 | row store 747 B/row, projection 48 B/row (65 before: segment dictionaries now shared), index 3.2 B/row; **1.069**: **confirmed** (the dirty set is empty here; it costs a `BTreeMap` entry and a bitmap bit per dirty row) |

### C2 (7c)

Commit 02985a1 (before the code review fixes, which add tests, explain and a merge
optimization), `release-checked`, ten minutes: 1 167 221 commits, **7 560 observations, 0
divergences**; index candidates 234 044 960, of which 3 561 193 (1.5 %) were dirty and
rechecked; 2 prunes skipped; 1 181 dirty-set copies; `fetch_fallbacks` 0 (asserted). The
harness queries the index through `index_lookup` and `facet_counts`, not `index_scan`, so the
projection fetch under concurrency is covered by the stress test (≥ 50 projection fetches with
compactions, asserted with `fetch_fallbacks == 0`), not by C2.


## Phase 12 re-run

Same machine (10 cores, aarch64, 16 KiB pages) and method as V3 (7c): `rizzdb-experiment v3`
with defaults (`--rows 1000000 --seed 1`), `release` profile, `SimVfs`, 2 warm-up and 9
interleaved index/column pairs per figure, medians; a timed call is `execute(&view, &query)`
including dropping its result. Phase 12 made query results columnar (ADR-0021): the executor
moves the scan's columns into the result (or gathers them once), and rows are assembled only
when a caller asks (`ResultSet::rows()`, `to_rows()`).

**Builds** (2026-11-03, one session, nothing else running; each build in its own worktree and
target directory):

- **before** = 514d209 (Phase 11 closed; row results);
- **after** = local branch `phase12-v3-after` (head 53aa93a, not pushed): 514d209 with only the
  `Work-Item: phase-12/*` commits cherry-picked in order — 886f9d5, c2e250a, 834a149 (items
  1–3), 28b03ee (their code review), a8ea3e4 (item 4's harness) as 1c4c239, 652e47c, 47f7c88,
  6cee17a, 53aa93a. `main`'s 1b407b9 (a Phase 11 stress-test fix, test only) is left out; the
  branch's tree differs from a8ea3e4 only in `crates/rizzdb-txn/tests/stress.rs`.

Three runs of each, alternating before, after, before, …; per category and figure the
verdict uses the median of the three per-run speedups. Times below are medians of the three
runs' medians. Only the after build runs the traced lookups and the `to_rows()` calls (outside
the timing, between one category's timed pairs and the next category's); any effect of that
extra work on the following category's timings is bounded by the noise control below.

A second session (same day, after the first and after the correctness run) ran the 7c harness
build 846e95f and before (514d209) alternately, three runs each, same parameters, to test
whether the slower before build is code or machine (see "Before vs 7c").

### V3 (Phase 12)

| Category | Selectivity | Result rows | Build | Lookup: index / column | Speedup (runs → median) | Count: index / column | Speedup (runs → median) |
| --- | --- | --- | --- | --- | --- | --- | --- |
| c0002 | 5.357 % | 53 570 | before | 5.46 / 11.35 ms | 2.2, 2.0, 2.0 → 2.0× | 0.385 / 5.16 ms | 13.4, 13.6, 14.5 → 13.6× |
| | | | after | 2.33 / 8.52 ms | 3.7, 3.7, 3.5 → 3.7× | 0.382 / 5.11 ms | 13.3, 13.9, 13.3 → 13.3× |
| c0013 | 0.972 % | 9 718 | before | 1.33 / 7.19 ms | 5.4, 5.6, 5.1 → 5.4× | 0.0710 / 3.95 ms | 55.7, 55.3, 54.0 → 55.3× |
| | | | after | 0.467 / 6.33 ms | 13.1, 13.5, 14.2 → **13.5×** | 0.0705 / 3.89 ms | 55.2, 54.8, 53.3 → 54.8× |
| c0025 | 0.504 % | 5 045 | before | 0.602 / 6.65 ms | 11.3, 11.0, 9.1 → 11.0× | 0.0399 / 3.83 ms | 98.1, 88.5, 96.0 → 96.0× |
| | | | after | 0.215 / 6.02 ms | 29.4, 27.9, 28.2 → **28.2×** | 0.0385 / 3.76 ms | 96.2, 97.7, 97.5 → 97.5× |
| c0116 | 0.100 % | 1 001 | before | 0.094 / 5.73 ms | 58.5, 61.2, 62.1 → 61.2× | 0.0117 / 3.68 ms | 308.6, 322.1, 314.9 → 314.9× |
| | | | after | 0.043 / 5.62 ms | 131.7, 135.3, 133.8 → **133.8×** | 0.0118 / 3.63 ms | 313.3, 308.0, 304.7 → 308.0× |

Saved by the columnar result (before − after, medians):

| Category | Result rows | Index path | Column path | `to_rows()` (after, index / column) |
| --- | --- | --- | --- | --- |
| c0002 | 53 570 | 3.14 ms | 2.83 ms | not measured |
| c0013 | 9 718 | 0.866 ms | 0.866 ms | 0.442 / 0.432 ms |
| c0025 | 5 045 | 0.387 ms | 0.636 ms | 0.245 / 0.229 ms |
| c0116 | 1 001 | 0.051 ms | 0.104 ms | 0.038 / 0.038 ms |

The two paths save the same amount only at 0.97 %; at 0.5 % and 0.1 % the column path saves
more, and at 5 % the index path does. **Unexplained:** the saving is about twice the
measured `to_rows()` cost (0.87 vs 0.44 ms at 0.97 %), although the before build's row
building (`get` per cell, a `Vec` per row, dropped inside the timed call) is the same work.
Not measured; one hypothesis is that `to_rows()` runs nine times on a warm, pre-built result
while the before build assembles rows right after the fetch with colder caches and another
allocator state. Recorded for Phase 17, not attributed further.

**Noise control** (count medians, which this phase does not change; ±10 % required): every
category passes in the first session, so no session was repeated.

| Category | Count index before / after | Diff | Count column before / after | Diff |
| --- | --- | --- | --- | --- |
| c0002 | 0.3853 / 0.3815 ms | −1.0 % | 5.162 / 5.113 ms | −1.0 % |
| c0013 | 0.0710 / 0.0705 ms | −0.6 % | 3.951 / 3.893 ms | −1.5 % |
| c0025 | 0.0399 / 0.0385 ms | −3.6 % | 3.833 / 3.760 ms | −1.9 % |
| c0116 | 0.0117 / 0.0118 ms | +0.4 % | 3.677 / 3.630 ms | −1.3 % |

**Client row assembly** (after only, reported only): `to_rows()` on one pre-built lookup
result per path, median of 9 calls (each including dropping the rows), and the lookup speedup
with it, `(column + to_rows_column) / (index + to_rows_index)`, per run → median.

| Category | `to_rows()` index / column | Lookup + `to_rows()`, median + median: index / column | Speedup with `to_rows()` (per-run sums) | Official speedup |
| --- | --- | --- | --- | --- |
| c0013 (0.972 %) | 0.442 / 0.432 ms | 0.909 / 6.76 ms | 7.39, 7.35, 7.60 → 7.4× | 13.5× |
| c0025 (0.504 %) | 0.245 / 0.229 ms | 0.460 / 6.25 ms | 13.87, 13.63, 13.26 → 13.6× | 28.2× |
| c0116 (0.100 %) | 0.038 / 0.038 ms | 0.081 / 5.66 ms | 64.83, 72.29, 70.48 → 70.5× | 133.8× |

Building rows costs about 45 ns per row (0.44 ms for 9 718 rows of three values), close to
P0's ~400 µs estimate for result building, and the same on both paths.

**Counters and traces** (after, every run identical): index candidates 1 733 350, rechecked
0 (dirty set empty), projection fetches 52, store fetches 0. Before: 1 664 016 / 0 / 48 / 0,
as in 7c; the after harness runs one extra traced lookup per category on each path (4 more
index lookups, 69 334 candidates). Lookup traces on both paths, every category and run: 3
moved, 0 gathered columns (the zero-copy path; the 3 000-row V3 test asserts the same, B1).

Reported only, the ~1 % category (c0013) after 5 % of rows were updated and pumped:

| State | Build | Index / column (runs) | Speedup | Rechecked / candidates |
| --- | --- | --- | --- | --- |
| dirty set non-empty | before | 12.21–12.43 / 13.25–13.54 ms | 1.1× | 5 203 / 106 898 |
| | after | 11.45–11.53 / 12.63–12.83 ms | 1.1× | 5 203 / 106 898 |
| after GC (dirty set empty) | before | 11.83–11.97 / 14.09–14.27 ms | 1.2× | 0 / 106 898 |
| | after | 10.69–10.71 / 12.86–13.03 ms | 1.2× | 0 / 106 898 |

The dirty variant was 4.3× / 4.0× in 7c; both Phase 12 builds give 1.1–1.2×, so the drop is
not from this phase. In both builds the index path takes about 11–12 ms (7c: 2.66 ms)
while the column path slowed far less (12.6–13.5 ms; 7c: 11.33 ms).

### Before vs 7c (session 2)

846e95f (the 7c harness commit) and 514d209 (before), alternating, three runs each, medians
of the run medians, speedup as median of per-run speedups:

| Figure | 846e95f (7c) | 514d209 (before) |
| --- | --- | --- |
| c0002 lookup, index / column | 4.33 / 10.36 ms, 2.4× | 5.12 / 11.27 ms, 2.2× |
| c0013 lookup | 0.811 / 6.65 ms, **8.1×** (8.1, 7.6, 8.3) | 1.256 / 7.18 ms, **5.7×** (5.7, 5.9, 5.6) |
| c0025 lookup | 0.388 / 6.07 ms, 15.7× | 0.613 / 6.41 ms, 10.5× |
| c0116 lookup | 0.077 / 5.64 ms, 72.9× | 0.100 / 5.72 ms, 57.6× |
| counts c0002 / c0013 / c0025 / c0116 | 14.1×, 54.2×, 95.0×, 277.3× | 13.5×, 55.6×, 99.4×, 315.8× |
| c0013 after 5 % updates, dirty, index / column | 2.49 / 10.91 ms, **4.4×** | 12.18 / 13.20 ms, **1.1×** |
| same, after GC | 2.88 / 12.17 ms, 4.2× | 11.81 / 14.04 ms, 1.2× |

The 7c build reproduces its recorded figures on this machine today (8.1× vs 8.2× at 0.97 %;
4.4× / 4.2× vs 4.3× / 4.0× dirty), and before's figures repeat session 1 (5.7× vs 5.4×). So
the slower lookup (8.1× → 5.7× at 0.97 %) and the dirty-variant drop (4.4× → 1.1×, the
index path 2.5 → 12.2 ms) are **code changes between 846e95f and 514d209 (Phases 8–11), not
the machine**. Which change causes them was not bisected; that the projection fetch through
the Phase 11 delta log is the cause is a hypothesis, not measured. A Phase 17 item: bisect
846e95f..514d209 and profile the dirty-variant index lookup.

**Verdict: confirmed** under the Phase 7 rule (index ≥ 10× column at every category ≤ 1 %,
for lookups and counts): lookups 13.5× at 0.97 %, 28.2× at 0.5 %, 133.8× at 0.1 %; counts
54.8×, 97.5×, 308.0×. The official figure excludes client row assembly: per ADR-0021, rows are
assembled only at an API boundary that needs them, and the timed call returns the columnar
result. Including `to_rows()` on both paths, the lookup at 0.97 % is 7.4× (below 10×; 13.6×
and 70.5× at 0.5 % and 0.1 %), because assembling 9 718 rows (0.44 ms) costs about as much
as finding and fetching them through the index (0.47 ms). Whether V3 should be judged with or
without client row assembly is an item for the P1 joint review.

### Correctness and crash loop (Phase 12)

- **Ten-minute correctness run** (`rizzdb-experiment correctness --rows 1000000 --seconds 600
  --commit-rate 2000`, `release-checked`) on a8ea3e4 (`main` with item 4's harness; the run
  script printed `git rev-parse --short HEAD` = a8ea3e4 and built the `release-checked`
  profile before the run, and the log's `/usr/bin/time` line names
  `target/release-checked/rizzdb-experiment correctness …`): 1 166 331
  commits, 5 203 502 rows written, 24 conflicts, 19 checkpoints, 118 compaction and 9 index
  rebuild requests, 4 592 historical reads (6 `SnapshotTooOld`). Shadow oracle: **23 282
  observations checked, 0 divergences**; exit 0. Forced column executions 9 436 answered, 0
  refused; forced index 6 988 answered, 60 refused (Phase 11 traced its 64 to the requested
  index rebuilds; not checked in this run); automatic path fell back 61 times; `fetch_fallbacks` 0. Peak RSS 3.0 GiB
  (2 259 MiB at 62 s, 2 787 MiB at 541 s; the Phase 11 trend).
- **Crash loop** (`rizzdb-experiment crash --iterations 20`, 20 000 rows): run by the same
  script right after the correctness run, with the same `target/release-checked` binary at
  a8ea3e4; its log records only the output, not the commit or the command:
  **20/20** recoveries, 19 on the last acknowledged commit and 1 including the in-flight
  commit, 9 921 commits, 22 checkpoints, 1 476 commits interleaved with checkpoint reads.

## Post-Phase-12 fix (bisect)

2026-11-03, same machine, `release` profile, `rizzdb-experiment v3` with defaults (`--rows
1000000 --seed 1`), same method as the Phase 12 re-run (2 warm-up and 9 interleaved pairs per
figure, medians; three alternating runs per build, verdicts from the median of the per-run
speedups). Fixes on the branch after c7434fa: 23a287b (`fix(column)`) and 9de2f58
(`fix(bench)`), both `Work-Item: phase-11/bisect`.

### Bisect

`846e95f..514d209` (Phases 8–11), each commit built in its own worktree and target directory,
five V3 runs each (medians; ranges for the dirty variant), then seven alternating runs of the
commits around each step. Index-path figures (ms):

| Commit | Change | Dirty variant (c0013, 5 % updated) | c0013 lookup (0.97 %, clean) |
| --- | --- | --- | --- |
| a13c6e1 | Phase 8 | 2.45 | 0.795 |
| fa1c395 | real-disk commit measurement (bench) | 2.41 (7 runs: 2.50, 2.39–2.58) | 0.791 (7 runs: 0.790) |
| b95b2a2 | code review of Phase 10 items 6b–10: V3 keeps a shadow validator drained after setup | 2.71 (7 runs: 2.72) | 1.243 (7 runs: **1.204**, 1.160–1.544) |
| 49d82f3 | Phase 11: bitmap indexes on a persistent root | 2.63–2.70 | 1.24–1.40 |
| 5dd5a21 | Phase 11: size-triggered index prune | 2.70 (7 runs: 2.61, 2.57–2.64) | 1.252 |
| 4ae6d0d | Phase 11: synchronous projections on the delta log | 12.36–12.87 (7 runs: **12.22**, 12.12–12.79) | 1.25–1.61 |
| 9c73c92 | code review of Phase 11 item 8 | 12.98 | 1.50 |

Two culprits:

1. **4ae6d0d, the dirty variant (2.6 → 12.2 ms).** `DeltaRoot::fetch` binary-searched the
   sorted tail and every sorted run for every id. About 95 % of the fetched ids have no entry
   in the delta (5 % of rows updated), and V3 has 48 tier-0 runs because it runs no executor
   and nothing merged them: 49 searches per absent id. A trace prototype confirmed it, and
   two prototypes measured the fix space at 48 runs (bisect session, five runs each, index
   path): unchanged 12.42–12.61 ms; one k-way merge of the delta plus a merge join with the ids
   4.37–4.58 ms; run merges only (`maintain` before the timing) 3.10–3.56 ms; both 3.30–3.61 ms.
2. **b95b2a2, the clean 0.97 % lookup (0.79 → 1.21 ms).** The only V3 change in it is a
   shadow validator (a full copy of the table fed from a subscription) that stays alive, drained
   once after setup, through the timed section. It touches nothing on the lookup's path; the
   shift is attributed to allocator and memory state (hypothesis, not profiled).

### Fixes

- **Engine (23a287b):** the delta log keeps a `RowSet` per generation, a bit per row with an
  entry, in pages of atomic words under a sorted page directory, published with the root (it
  replaces the writer's `rows: HashSet<u64>`). The single writer sets a row's bit before it
  publishes a root covering the row's first entry; a reader may see later bits, which only
  send it to its own root's exact tail and runs. A fetched id without an entry costs one
  row-set test, whatever the run count; the tail is sorted only once an id has an entry. Chosen
  over the merge join (4.4 ms at 48 runs in the prototype, against 2.2 ms here; with merged
  runs 3.3–3.6 ms against 1.8–1.9 ms; different sessions, both measuring 12.4–12.7 ms for the
unchanged code): **decided by agent judgment (delegated 2026-11-02)**.
  Tests: a proptest with rows over many row-set pages against the oracle and a loom model of a
  fetch racing appends across two pages (both fail when the bit is not set, checked by hand).
- **Harness (9de2f58):** (a) after the coverage waits of the 5 % update phase, the projection's
  maintenance steps until idle, as its task would (the index is not stepped, so its dirty set
  stays: 5 203 rechecked as before); the log line reports 50 000 delta entries and **48 → 3
  runs** (tail 848) in every run. (b) The shadow validator still checks every record of setup,
  then is dropped (drained, unsubscribed, its state freed) before anything is timed; the 5 %
  update phase is therefore not shadow-validated any more.

### V3 (post-fix)

Builds: **before** = c7434fa (`origin/main` tip the branch started from; every log's first
line is the build's `git rev-parse HEAD`: c7434fa68b73…), **engine only** = 23a287b
(23a287bf293b…, old harness: 48 runs, validator alive), **after** = 9de2f58 (9de2f58a6c81…).
Command per log: `rizzdb-experiment v3` (defaults, `release`), binaries built with
`cargo build --release -p rizzdb-bench --bin rizzdb-experiment` per commit. Session 1 alternated
before, engine only, after (three rounds, 07:27–07:28 UTC, load 1.3–1.4); session 2, before and
after (three rounds, 07:29, load 0.9–1.6).

| Category | Selectivity | Build | Session 1: lookup index / column | Speedup (runs → median) | Session 2: lookup | Speedup |
| --- | --- | --- | --- | --- | --- | --- |
| c0002 | 5.357 % | before | 2.56 / 8.76 ms | 3.4, 3.5, 3.3 → 3.4× | 2.40 / 8.57 ms | 3.6× |
| | | engine only | 2.46 / 8.55 ms | 3.5× | | |
| | | after | 2.50 / 8.81 ms | 3.5, 3.4, 3.5 → 3.5× | 2.17 / 8.51 ms | 3.9× |
| c0013 | 0.972 % | before | 0.734 / 6.94 ms | 9.4, 9.1, 9.4 → 9.4× | 0.600 / 6.37 ms | 9.3, 10.6, 15.5 → 10.6× |
| | | engine only | 0.672 / 6.75 ms | 10.2, 7.9, 10.0 → 10.0× | | |
| | | after | 0.662 / 6.86 ms | 9.8, 8.9, 11.0 → **9.8×** | 0.543 / 6.50 ms | 11.0, 12.0, 14.0 → **12.0×** |
| c0025 | 0.504 % | before | 0.360 / 6.31 ms | 17.2× | 0.364 / 6.23 ms | 17.6× |
| | | engine only | 0.357 / 6.36 ms | 18.2× | | |
| | | after | 0.343 / 6.19 ms | 18.1× | 0.242 / 6.00 ms | 24.8× |
| c0116 | 0.100 % | before | 0.095 / 5.88 ms | 63.2× | 0.093 / 5.78 ms | 61.9× |
| | | engine only | 0.086 / 5.84 ms | 66.7× | | |
| | | after | 0.074 / 5.89 ms | 79.9× | 0.066 / 5.68 ms | 86.3× |

Counts (session 1 / session 2, median speedups): before 14.3 / 13.9×, 52.3 / 54.4×,
84.2 / 94.2×, 229.6 / 272.0×; after 14.3 / 13.9×, 50.0 / 54.7×, 93.9 / 85.5×, 202.3 / 302.0×.
Counters, every run of every build: 1 733 350 candidates, 0 rechecked, 52 projection fetches, 0
store fetches.

The clean lookups do not use the changed code (setup compacts, so the delta is empty and has
no runs), and the validator drop moves them by less than the noise: before → after −10 % at
0.97 % in both sessions, but the run-to-run spread is as large (session 2: 9.3–15.5× for
before). **The b95b2a2 shift does not reproduce at c7434fa** (before, validator alive: 0.73 /
0.60 ms, not 1.2 ms); it changed between 9c73c92 and c7434fa (Phase 12 or later), not
bisected. These lookups are also slower than in the Phase 12 re-run (after: 0.467 ms at 0.97 %,
13.5×) on the same code path; today's machine state (another agent building on the same
machine, a full disk) is the likely cause, not measured. The Phase 12 verdict is therefore
not re-judged from these figures: they are a same-session comparison, and the fixes do not
change the clean path.

Reported only, c0013 after 5 % of rows were updated (index / column, ms; speedup per run →
median; rechecked / candidates in every run 5 203 / 106 898 dirty, 0 / 106 898 after GC):

| State | Build | Session 1 | Speedup | Session 2 | Speedup |
| --- | --- | --- | --- | --- | --- |
| dirty | before | 12.50–12.72 / 13.57–13.88 | 1.1× | 11.23–12.23 / 12.65–13.62 | 1.1× |
| | engine only (48 runs) | 2.18–2.40 / 13.41–13.50 | 5.6, 6.2, 6.2 → 6.2× | | |
| | after (3 runs) | 1.72–2.06 / 11.95–12.94 | 7.0, 6.3, 6.6 → **6.6×** | 1.54–2.00 / 11.32–12.52 | 6.3, 6.8, 7.3 → **6.8×** |
| after GC | before | 11.36–11.98 / 13.72–13.89 | 1.2× | 10.51–11.19 / 12.56–13.51 | 1.2× |
| | engine only (48 runs) | 1.37–1.43 / 13.29–13.58 | 9.3, 9.9, 9.8 → 9.8× | | |
| | after (3 runs) | 0.85–1.22 / 11.28–12.90 | 13.2, 10.6, 12.1 → **12.1×** | 0.80–1.10 / 11.45–12.50 | 11.9, 11.4, 14.3 → **11.9×** |

The dirty variant's index path goes from 12.2–12.7 ms to 1.8–1.9 ms (medians), below 7c's
2.66 ms (4.3×; 2.49 ms re-measured in the Phase 12 session) and the bisect's pre-4ae6d0d
2.4–2.7 ms; after GC 1.0 ms (7c: 3.13 ms, 4.0×). The row set alone does most of it (12.7 →
2.2 ms with 48 runs still there); the harness commit (merged runs and the validator dropped,
not separated) takes another 0.3 ms dirty and 0.3 ms after GC, and about 1 ms off the column
path (13.4 → 12.3 ms dirty; its merge reads 3 runs instead of 48).

**Noise control** (count medians, before → after, ±10 % required): column counts pass in both
sessions (−3.7 % to +6.0 %). Index counts: c0002 −0.4 / +0.7 %, c0013 +4.6 / −3.0 %, c0025
−12.3 / +5.9 %, c0116 +15.8 / −11.7 %: the two smallest (12–19 µs) fail, c0025 in session 1
only and c0116 in both sessions with opposite signs, so at that scale they measure timer
noise, not a shift (neither fix touches the count path). The dirty-variant and after-GC
changes (6× and 11×) are far outside it.
