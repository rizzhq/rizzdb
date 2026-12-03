# Phase 23 results — ordered secondary indexes

- **Commits measured:**
  - pre: `d999aa9` (item 0: the `indexes` suite and the `history rows fetched/op` line, before
    any index code);
  - post: `1c57e7cc3331ba05a8b50973325e9de0e90f3be2` (items 1–13b and every review fix).
- **Host:** GCE `c3-standard-4-lssd` Spot, us-central1-a, through the bench gateway, suite
  `indexes` (`reads` plus `eshop --rate 180 --seconds 120`; spec, Measurement).
- **Runs:** `p23-pre-1..3` and `p23-post-1..3`; figures are medians of three. Raw outputs:
  [`raw/`](../../experiments/raw/).
- **Kernel:** `6.1.0-56` in all six runs (the image of `p22-post-4..7`), so no control run was
  needed.

## Gains (exits 8 and 11)

Paced e-shop at 180 ops/s (both sides 187 ops/s achieved, 4 327 history samples in every
run):

| | Pre | Post | Criterion | Met |
| --- | --- | --- | --- | --- |
| history rows fetched/op, mean (max) | 208 (4 381) | **9.2 (20)** in every post run | ≤ 21 in every post run | yes |
| history service-time p99 | 44.9 ms | **3.48 ms** (0.077 ×) | ≤ 0.5 × pre, ≥ 2 000 samples | yes |
| history p50, service time | 184 µs | 396 µs (2.15 ×) | ≤ 1.5 × pre | **no** |
| history p50, from scheduled start | 313 µs | 499 µs (1.59 ×) | | (reported) |
| checkout p50 (service) | 865 µs | 746 µs (0.86 ×) | ≤ 1.1 × | yes |
| cart p50 (service) | 560 µs | 561 µs (1.00 ×) | ≤ 1.1 × | yes |
| price_stock p50 (service) | 521 µs | 550 µs (1.06 ×) | ≤ 1.1 × | yes |

The scheduled-start p50s of checkout, cart and price_stock are 0.86 ×, 0.99 × and 1.03 ×, so
those rows pass by either latency. The scheduled-start history p99 fell from 91 ms to 49 ms.

Closed loop, 120 s:

| | Pre | Post | Criterion | Met |
| --- | --- | --- | --- | --- |
| ops/s | 370 | **441** (1.19 ×) | ≥ 0.95 × pre | yes |
| history p50 / p99 | 145 µs / 127 ms | 407 µs / 18.5 ms | reported | |
| checkout / cart / price_stock p50 | 1.29 / 0.93 / 0.89 ms | 0.85 / 0.92 / 0.78 ms | reported | |
| facet p50 / p99 | 16.0 / 283 ms | 13.8 / 243 ms | reported | |

Index read kinds, `lsm-reads`, LSM warm, against the same runs' primary-key kinds:

| | Post | Reference figure | Ratio | Criterion | Met |
| --- | --- | --- | --- | --- | --- |
| unique point through `(category, id)` | 7.92 µs | point by key 4.17 µs | 1.90 × | ≤ 4 × | yes |
| first 100 rows of a category | 93.7 µs | `multi_get` of 100 `RowId`s 152.7 µs | 0.61 × | ≤ 1.5 × | yes |
| the same 100 entries, key only | 41.2 µs | key range of 100 110.1 µs | 0.37 × | ≤ 0.5 × | yes |

Cold: 14.5, 101 and 42.2 µs. Each figure is close to the spec's cost model (2–3.5 ×, about
0.25–0.35 × plus the `multi_get`, about 0.3 ×).

- **History now reads what it returns.** The heaviest customer's history went from building
  all 4 381 of its orders to reading 20 of them. That is why its service-time p99 fell 13 ×
  and the closed loop's history p99 7 ×. With that CPU no longer spent, the closed loop runs
  19 % more operations.
- **The one miss is the light customer.** Under Zipf 0.8 most customers hold one or two
  orders. For them, pre answered history with a bitmap probe and a `multi_get` of a row or
  two. Post plans a query, seeks the index tree and builds a batch. The query layer's fixed
  cost doubles the median history service time (184 → 396 µs). The p50 gate was there to
  catch exactly this. It is recorded as a miss (decision log row 18), not moved. It is carried
  to Phase 24, whose facet queries go through the same planner, and to the end-of-P2 review as
  input to the P3 query engine.

## No regression (exit 10)

| | Pre | Post | Criterion | Met |
| --- | --- | --- | --- | --- |
| `lsm-reads` point by key, cold p50 | 11.29 µs | 11.30 µs (1.00 ×) | ≤ 1.05 × pre | yes |
| `lsm-reads` point by key, warm p50 | 4.14 µs | 4.17 µs (1.01 ×) | ≤ 1.05 × pre | yes |
| `lsm-reads` key range of 100, blocks per op | 4.33 | 4.27 | ≤ pre + 0.5 | yes |
| `latency --storage lsm`, commit p50 | 39.5 µs | 43.2 µs (1.095 ×) | ≤ 1.1 × pre | yes |
| `eshop-analytics` warm Q1 / Q2 / Q3 | 1.14 / 1.63 / 1.60 s | 1.14 / 1.63 / 1.54 s | ≤ 1.05 × pre | yes (1.00 / 1.00 / 0.96 ×) |
| `eshop-analytics` checksums | | equal to pre in every run | equal | yes |

- **Commit p50 passes at the edge.** The three post runs are 40.6, 50.0 and 43.2 µs; pre's
  are 39.5, 37.4 and 39.5 µs. Its median ratio is 1.095 ×, and one run is an outlier.
- **Point by `RowId`:** cold 8.28 → 8.50 µs, warm 1.84 → 1.85 µs (reported).

### The carried Phase 22 regression (item 13b)

Item 13b profiled the warm point path. It made `Key` hold short keys inline, and it made the
key log's tail scan borrow its entries instead of cloning each one. Locally the point read
lost about 21 % of its instructions. On the gateway, warm point by key is unchanged within
noise: 4.14 µs pre, at the Phase 22 code, against 4.17 µs post.

The Phase 22 regression is therefore **not recovered**. Warm point by key stays 1.21 × Phase
22's pre (3.44 µs, on the older kernel) and 1.13 × its control run `p22-pre-4` (3.69 µs, same
kernel). The likely reason is that the warm pass reads mostly from cached blocks with small
memtables, where the tail scan is short. The remaining cost per read is in the block read and
the row build, which is the row materialization Phase 21 already carried to Phase 25. The
regression goes there with it (decision log row 18). Phase 23's own no-regression gate against
its pre is met.

## Correctness (exit 9)

The full definition of done, including loom and `RIZZDB_LSM_TINY`, passed on the measured
commit: 1 038 of 1 038 tests, and again with tiny LSM settings. The model differential covers
unique, non-unique, composite, nullable and `Float64` indexes and index DDL on all three
storages; spec note 14 lists two stated gaps. The crash loop with build crash points ran a
1 200-run local release-checked campaign (note 15). Five rounds of agent review were resolved
in commits `0812972`, `3cb1f19`, `09128e6`, `b4a6fb3`, `37d721f` and `a58f629`.

## Cost

Six gateway runs (`p23-pre-1..3`, `p23-post-1..3`), about $2.5 (each run about 25 minutes of
machine time). The spec estimated $1–2.


**Correction (2026-11-18):** this figure was an estimate at about $1 an hour of machine time, never checked against billing. The billing console of `jsedlacek-nexdb-bench` shows Compute Engine at 45.4 Kč (about $2) for all P2 gateway runs through 2026-11-17, about 35 runs, so a run costs about 1.3 Kč (about $0.06) and this phase's runs cost roughly a seventh of the figure above (decision log row 25).
