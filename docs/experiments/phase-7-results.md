# Phase 7 results

Measurements of the first end-to-end experiment ([Phase 7 spec](../specs/phase-7-experiment.md)),
2026-11-01. Each figure names the run it comes from. Machine: 10 cores (aarch64, 16 KiB pages),
15 GB RAM. All data lives in memory under `SimVfs`, so `fsync` is a memory copy and commit
throughput is not interpreted (ADR 0003). Measurement runs use the `release` profile; the
correctness runs use `release-checked` (opt-level 3, debug assertions).

Harness commit for the measurements: a7a3da8 (after the Phase 7 code review). The one-hour
correctness run used 1251b82, before the review added the automatic-path check (see run C2).

## Verdicts

| # | Hypothesis | Threshold (fixed before measuring) | Phase 7 result | Phase 7b re-run | Verdict |
| --- | --- | --- | --- | --- | --- |
| V1 | Column scan ≥ 5× row scan with ≤ 5 % delta | ≥ 5× at 0 %, 1 %, 5 % | 0.67×, 0.61×, 0.62× | 7.57×, 6.43×, 4.62× | **Falsified** (at 5 % only, after 7b) |
| V2 | p99 lag ≤ 100 ms at 10 000 updated rows/s | projection and index, sustained | 8.3 ms / 1.9 ms, sustained | not re-run (maintenance unchanged) | **Confirmed** |
| V3 | Index ≥ 10× column at ≤ 1 % selectivity | every category ≤ 1 % | 20.5×, 37.6×, 150.7× (lookup) | 1.4×, 2.5×, 20.1× (lookup) | **Falsified** (after 7b; was confirmed against the slow column path) |
| V4 | Projection + index memory ≤ 2× row store | ≤ 2.0 | 1.091 | not re-run (layout unchanged) | **Confirmed** |

The Phase 7b re-run ([spec](../specs/phase-7b-column-execution.md), commits a719b96, c3879d8)
changed the column path and the shared grouping, nothing else; its figures are in
[Phase 7b re-run](#phase-7b-re-run). The Phase 7 sections below are kept as measured.

## Correctness (exit criteria 1–3)

### C1: one-hour correctness run

`nexdb-experiment correctness --rows 1000000 --seconds 3600 --commit-rate 2000`, 4 writers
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

`nexdb-experiment v1`: `SUM(value) GROUP BY category`, quiescent, pinned snapshot, 2 warm-up
pairs then 9 interleaved row/column pairs, medians; delta rows verified with the accessor.

| Delta | Delta rows | Row path | Column path | Speedup |
| --- | --- | --- | --- | --- |
| 0 % | 0 | 151.5 ms | 225.6 ms | 0.67× |
| 1 % | 10 000 | 156.5 ms | 255.4 ms | 0.61× |
| 5 % | 50 000 | 167.2 ms | 271.6 ms | 0.62× |
| 20 % (reported only) | 200 000 | 195.1 ms | 309.2 ms | 0.63× |

Micro-measurement (reported only): decoding the 1M-row segment value by value and summing per
group directly on the `nexdb-column` API takes 75.2 ms, a third of the column path. The cause
is in [findings F1](phase-7-findings.md#f1-the-column-path-materializes-rows). The first
measurement (before the review fixes, same code path) gave 0.66× / 0.60× / 0.61× / 0.64×.

### V2: maintenance lag

`nexdb-experiment v2 --seconds 30 --rate 10000`: 100-row update commits paced at 100/s, lag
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

`nexdb-experiment v3`: `category = c` selecting `id, category, value`, and `COUNT(*)`, same
timing method as V1.

| Category | Selectivity | Lookup: index / column | Speedup | Count: index / column | Speedup |
| --- | --- | --- | --- | --- | --- |
| c0002 | 5.357 % | 26.5 / 141.6 ms | 5.3× | 27.6 / 140.5 ms | 5.1× |
| c0013 | 0.972 % | 6.52 / 133.8 ms | 20.5× | 7.90 / 133.3 ms | 16.9× |
| c0025 | 0.504 % | 3.56 / 134.1 ms | 37.6× | 4.46 / 133.2 ms | 29.9× |
| c0116 | 0.100 % | 0.88 / 132.6 ms | 150.7× | 0.99 / 131.8 ms | 133.5× |

### V4: memory

`nexdb-memory --rows 1000000`: live heap from a counting allocator, minus the `SimVfs`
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

`nexdb-experiment latency --seconds 60`: 2 writers paced at 1 000 commits/s in total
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
| `nexdb-memory --workload 600` (correctness workload, 1M rows, counting allocator) | 1.04 GB after setup, then 1.2–1.8 GB, no trend over 10 min; `SimVfs` 153–166 MiB | — |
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

