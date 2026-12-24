# Phase 21 results — narrow authority, batched and lazy LSM reads

- **Commits measured:**
  - pre: `d0d57ba` (the script-only commit adding suite `reads`, before work item 1);
  - post: `0cf791e79210f22c4701524fa6fb4d5e0f96d1b9` (items 1a–8b, the review fixes, the
    resident cache charge of note 34 and the clustered `lsm-reads` operations).
- **Host:** GCE `c3-standard-4-lssd` Spot, us-central1-a, as Phases 18 and 20. Launched through
  the bench gateway, suite `reads` (spec, Measurement).
- **Runs:** `p21-pre-1..3` and `p21-post-4..6`. Figures are medians of three. Raw outputs:
  [`raw/`](../../experiments/raw/).
  - `p21-post-1/2` at `7b6471b`, before the cache fix, are kept in `raw/` as a record only.
    They found the warm-read regression of review-log row "9 / gateway runs p21-post-1/2".
    `p21-post-3` was not run.
- **Phase 18 column:** the Phase 18 medians from the spec's exit 5 table and
  [phase-18-results.md](phase-18-results.md), for orientation only. Every criterion is
  post against pre.

## LSM read path (`lsm-reads --rows 1000000 --ops 20000`, `SimVfs`, exit 5)

| Operation | Phase 18 | Pre | Post | Criterion | Met |
| --- | --- | --- | --- | --- | --- |
| key range of 100, blocks per op | 91.8 | 91.8 | **4.33** | ≤ 10 | yes |
| key range of 100, warm p50 | 134 µs | 132.1 µs | 107.7 µs (0.82×) | ≤ 0.5 × pre | **no** |
| point by RowId, cold: values decoded / blocks per op | — | (eager, ≈ entries per block) | 0.99 / 1.001 | values ≤ blocks | yes |
| point by key, cold: values decoded / blocks per op | — | (eager) | 0.99 / 2.001 | values ≤ blocks | yes |
| point by RowId / by key, cold: blocks per op | 1.0009 / 2.0009 | 1.001 / 2.001 | 1.001 / 2.001 | ≤ pre + 0.01 | yes |
| point by RowId, cold / warm p50 | 31.0 / 2.2 µs | 30.6 / 1.94 µs | 8.10 / 1.71 µs | ≤ 1.05 × pre | yes (0.26× / 0.88×) |
| point by key, cold / warm p50 | 36.7 / 5.8 µs | 36.3 / 4.86 µs | 10.8 / 3.87 µs | ≤ 1.05 × pre | yes (0.30× / 0.80×) |
| RowId range of 10 000, warm p50 | 3.34 ms | 3.23 ms | 3.27 ms | ≤ 1.05 × pre | yes (1.01×) |
| multi_get of 100 RowIds, warm p50 | — | — | 130 µs vs 144.6 µs for 100 gets (0.90×) | ≤ 0.5 × 100 gets | **no** |

Reported, not gated:

| Operation | Pre | Post |
| --- | --- | --- |
| RowId range of 100, cold / warm p50 | 53.3 / 27.0 µs | 50.7 / 26.4 µs |
| RowId range of 10 000, cold p50 | 2.98 ms | 2.90 ms |
| key range of 100, cold p50 | 129.7 µs | 106.3 µs |
| point by absent key, cold / warm p50 | 0.345 / 0.283 µs | 0.257 / 0.244 µs |
| multi_get of 100 RowIds, cold p50 (100 gets) | — | 139.6 µs (152.1 µs) |
| multi_get of 100 clustered RowIds, warm p50 (100 clustered gets) | — | 54.0 µs (106.0 µs), 0.51× |
| multi_get of 100 clustered RowIds, cold p50 (100 clustered gets) | — | 124 µs (176.8 µs), 0.70× |
| multi_get of 100 clustered RowIds, blocks per op (100 clustered gets) | — | 16.3 (86.4) |

- **Lazy decoding works as designed.** A cold point read decodes one value per touched row
  block instead of the whole block, and cold point reads are 3.3–3.8× faster. Warm point reads
  gained 12–20 %. Blocks touched are unchanged.
- **The key range no longer reads the row tree per key.** It touches 4.3 blocks instead of
  91.8, but its warm latency fell only 18 %. With every block cached, its time is dominated by
  building the 90 rows per op (the JSON-like value parse of each returned row), which the
  block count does not change. The ≤ 0.5× gate assumed the block reads were the cost. The
  miss is recorded (decision log row 14) and the row materialization is carried to Phase 25
  (projected batch execution).
- **`multi_get` with random ids misses.** 100 random ids out of 1 M fall into about 100
  different row blocks; one sorted pass saves the per-call setup, not block work, and the
  ratio stays at about 0.9 with every block cached. The clustered case (100 sorted ids in a
  1 000-RowId window, 16 blocks) is 0.51× warm and 0.70× cold. The gate was set before the
  data (decision log row 6) and is kept as missed, not moved; the clustered figures are
  reported (decision log row 14).

## No regression (exit 7)

`eshop --dir /mnt/nvme/eshop`, closed loop, 120 s:

| | Phase 18 | Pre | Post | Criterion | Met |
| --- | --- | --- | --- | --- | --- |
| ops/s | 95 | 99 | **359** (3.6×) | ≥ 0.95 × pre | yes |
| commits/s | 36 | 37 | 137 | — | |
| checkout p50 / p99 | — / 12.1 ms | 1.58 / 12.2 ms | 1.71 / 19.8 ms | p50 ≤ 1.1 × pre | yes (1.08×) |
| cart p50 / p99 | | 0.97 / 10.3 ms | 1.15 / 17.2 ms | p50 ≤ 1.1 × pre | **no** (1.18×) |
| price_stock p50 / p99 | | 0.82 / 9.3 ms | 1.27 / 17.8 ms | p50 ≤ 1.1 × pre | **no** (1.54×) |
| facet p50 / p99 | 73.6 ms / 1 015 ms | 72.9 / 958 ms | **16.1 / 279 ms** | reported | 0.22× |
| facet_global p50 / p99 | 3.66 / 19.1 ms | 3.63 / 17.3 ms | 14.4 / 52.6 ms | p50 ≤ 1.1 × pre | **no** (3.96×) |
| history p50 / p99 | | 1.16 / 334 ms | 0.13 / 126 ms | reported | 0.11× |
| analytics p50 / p99 | | 260 / 358 ms | 282 / 390 ms | p50 ≤ 1.1 × pre | yes (1.08×) |
| facet dirty max (each of 6 indexes) | 1 534 | 1 587 | 4 430 | — | |

| | Pre | Post | Criterion | Met |
| --- | --- | --- | --- | --- |
| `latency --storage lsm --seconds 60`, commit p50 | 38.2 µs | 39.7 µs | ≤ 1.1 × pre | yes (1.04×) |
| `eshop-analytics` warm Q1 / Q2 / Q3 (10 M lines) | 1.34 / 1.90 / 1.95 s | 1.23 / 1.86 / 1.91 s | Q2, Q3 ≤ 1.05 × pre | yes (0.98×, 0.98×) |

- **The e-shop runs 3.6× more operations per second** (37 → 137 commits/s). The filtered facet
  query, which held the CPU in Phase 18 (finding 1), fell from 73 ms to 16 ms at p50: its
  `index_scan` of six columns now returns a `Batch` from lazily decoded entries (items 5–7).
  `history` (an index lookup of whole rows) fell from 1.2 ms to 0.13 ms. P2 exit criterion 1's
  throughput part (≥ 72 commits/s closed loop) is met here already; its checkout p99 part at
  50 % load waits for the paced runs of later phases.
- **Three p50 rows of exit 7 miss, at 3.6× the load.** The closed loop has eight clients on four
  vCPUs, so per-operation latency includes the CPU taken by the other clients, and those now
  do 3.6× more work per second. Every write's p99 rose by about the same factor (1.6–1.9×).
  `facet_global` counts one bitmap index, and its cost grows with the index's dirty set, which
  is 2.8× larger (4 430 against 1 587 dirty rows), because about 4× more product writes
  (checkout and price_stock) happen in the same 120 s. That is the explanation the counters
  support. It was **not verified at equal load**: the gate as written compares closed-loop runs and assumed unchanged throughput. The
  miss is recorded as such (decision log row 14). Phase 22's pre and post runs run at
  about the same throughput, so their per-operation rows are comparable again; a paced
  comparison at equal load is left open for the end-of-P2 review.
- Commit latency and the analytics scans are unchanged, as expected.

## Cost

Eight gateway runs (`p21-pre-1..3`, `p21-post-1/2`, `p21-post-4..6`), about $3 (the spec
estimated $2.5 for six).


**Correction (2026-11-18):** this figure was an estimate at about $1 an hour of machine time, never checked against billing. The billing console of `jsedlacek-nexdb-bench` shows Compute Engine at 45.4 Kč (about $2) for all P2 gateway runs through 2026-11-17, about 35 runs, so a run costs about 1.3 Kč (about $0.06) and this phase's runs cost roughly a seventh of the figure above (decision log row 25).
