# Phase 24 results — facets v2: dirty on change, filtered counts, bitmap selection

- **Commits measured:**
  - pre: `d7a1ced` (items 0a–0b: the `facets` suite, the emulated facet v2, the `facet rows
    fetched/op` line, the fixed-cost kinds of `lsm-reads` and `facet-sel` on the pre code's
    forced paths);
  - post: `407709260b26ca05ed2dcb8c5c1f78392a2bff1b` (items 1–10, every review fix, and the
    fractions of item 9's note committed before the first post run).
- **Host:** GCE `c3-standard-4-lssd` Spot, us-central1-a, through the bench gateway, suite
  `facets` (`lsm-reads --rows 1000000 --ops 20000`, `latency --seconds 60 --storage lsm`,
  `eshop` closed loop, `eshop --rate 180 --seconds 120`, `facet-sel --rows 1000000
  --iterations 5`; spec, Measurement).
- **Runs:** `p24-pre-1..3` and `p24-post-1..3`; figures are medians of three. Raw outputs:
  [`raw/`](../../experiments/raw/).
- **Kernel:** `6.1.0-56` in all six runs, so no control run was needed.

## Headline

| Exit | Gate | Pre | Post | Met |
| --- | --- | --- | --- | --- |
| 1 | price-band facet dirty inserts ≤ 0.85 × pre, paced (equal work) | 262 | 209 (0.80 ×) | yes |
| 1 | the same, closed loop (8.2 × the operations post) | 612 | 2 618 (4.28 ×) | **no** |
| 1 | brand, category, color, size, material dirty inserts 0 in every post run | 0 | 0 | yes |
| 3 | `facet-sel` automatic p50 ≤ 1.25 × the fastest forced path, every point, row and column-primary tables | | ≤ 1.032 × (every run ≤ 1.063 ×) | yes |
| 4 | facet rows fetched/op ≤ 0.05 × pre in every post run, paced | 7 714 | 3.2 (0.0004 ×) | yes |
| 4 | the same, closed loop | 7 781 | 47.6 (0.006 ×) | yes |
| 4 | paced facet p50 / p99 ≤ 0.3 × pre (service time) | 4.74 / 87.2 ms | 0.90 / 6.06 ms (0.19 / 0.069 ×) | yes |
| 4 | paced facet_global p50 ≤ 1.5 × | 31.1 µs | 31.0 µs (1.00 ×) | yes |
| 4 | paced checkout / cart / price_stock p50 ≤ 1.1 × | 0.602 / 0.450 / 0.437 ms | 0.578 / 0.422 / 0.447 ms (0.96 / 0.94 / 1.02 ×) | yes |
| 4 | paced history p50 ≤ 1.1 × | 313 µs | 197 µs (0.63 ×) | yes |
| 4 | closed-loop ops/s ≥ 0.95 × pre | 452 | 3 677 (8.13 ×) | yes |
| 4 | closed-loop facet p99 ≤ 338 ms in every post run | 236 ms | 14.8, 14.7, 14.6 ms | yes |
| 5 | fixed-cost kinds, warm p50 ≤ 1.1 × pre | | 0.97–1.01 × | yes |
| 7 | point by key cold / warm p50 ≤ 1.05 × | 11.45 / 4.21 µs | 11.49 / 4.40 µs (1.00 / 1.045 ×) | yes |
| 7 | key range of 100, blocks per op ≤ pre + 0.5 | 4.27 | 4.27 | yes |
| 7 | Phase 23 index kinds warm p50 ≤ 1.1 × | | 0.97–1.02 × | yes |
| 7 | `latency` commit p50 ≤ 1.1 × | 41.7 µs | 32.5 µs (0.78 ×) | yes |

One gate is missed: exit 1's price-band dirty inserts in the closed-loop run. Its mechanism
is below ("Gains", exit 1).

## Gains (exits 1, 3 and 4)

### The facet operation (exit 4)

Paced e-shop at 180 ops/s (188 ops/s achieved on both sides, 7 662 facet and 4 271 history
samples in every post run), service time from execution start:

| | Pre | Post | Criterion | Met |
| --- | --- | --- | --- | --- |
| facet rows fetched/op, mean (max) | 7 714 (37 944) | **3.2 (34)** in every post run | ≤ 0.05 × pre in every post run | yes |
| facet p50 | 4.74 ms | **0.90 ms** (0.19 ×) | ≤ 0.3 × pre | yes |
| facet p99 | 87.2 ms | **6.06 ms** (0.069 ×) | ≤ 0.3 × pre | yes |
| facet_global p50 | 31.1 µs | 31.0 µs (1.00 ×) | ≤ 1.5 × pre | yes |
| checkout p50 | 602 µs | 578 µs (0.96 ×) | ≤ 1.1 × | yes |
| cart p50 | 450 µs | 422 µs (0.94 ×) | ≤ 1.1 × | yes |
| price_stock p50 | 437 µs | 447 µs (1.02 ×) | ≤ 1.1 × | yes |
| history p50 | 313 µs | 197 µs (0.63 ×) | ≤ 1.1 × (decision 14) | yes |
| history p99 | 3.36 ms | 1.56 ms | reported | |
| facet_global p99 | 193 µs | 57 µs | reported | |
| analytics thread p50 | 127 ms | 117 ms | reported (exit 7) | |

From the scheduled start the p50s are 0.96 / 0.17 (facet) / 0.95 / 0.94 / 1.00 / 0.66 × for
facet_global, facet, checkout, cart, price_stock and history, so every row passes by either
latency. The scheduled-start p99 of the writers fell from 35–37 ms to about 1 ms: the pre
facet's long fetches were what delayed the operations scheduled behind them.

Closed loop, 120 s:

| | Pre | Post | Criterion | Met |
| --- | --- | --- | --- | --- |
| ops/s | 452 | **3 677** (8.13 ×) | ≥ 0.95 × pre | yes |
| facet p99 | 236 ms | **14.8, 14.7, 14.6 ms** | ≤ 338 ms in every post run | yes |
| facet rows fetched/op, mean (max) | 7 781 (37 944) | 47.6 (554) | ≤ 0.05 × pre in every post run (47.3–47.8) | yes |
| facet p50 | 13.5 ms | 1.27 ms | reported | |
| commits/s | 174 | 1 349 | reported | |
| checkout / cart / price_stock p50 | 0.82 / 0.81 / 0.75 ms | 1.28 / 2.40 / 2.28 ms | reported | |
| checkout / cart / price_stock p99 | 18.6 / 17.6 / 17.5 ms | 12.8 / 12.3 / 12.3 ms | reported | |
| history p50 / p99 | 373 µs / 16.9 ms | 216 µs / 5.4 ms | reported | |
| analytics thread p50 | 276 ms | 242 ms | reported | |

- **The facet reads what it rechecks, not what it matches.** Pre fetched every row of the
  more selective filter (7 714 a query on average) and counted in the client. Post is one
  `rizzdb_query::facets` call on the bitmap path: the counts come from container operations,
  and only committed dirty candidates are read, 3.2 rows a query paced (cost model ≈ 0.005
  ×, measured 0.0004 ×). The paced p50 fell to 0.19 × (cost model 0.04–0.15 ×) and the p99 to
  0.069 ×.
- **The closed loop is no longer bound by the facet.** With the facet at a tenth of its
  time, the same four vCPUs run 8.1 × the operations and 7.8 × the commits. The writers'
  p50s rise at that load (cart 2.96 ×, price_stock 3.04 ×), while their p99s fall by about
  30 %; the closed loop gates only ops/s and the facet p99.

### Dirty on change (exit 1)

| | Pre | Post | Criterion | Met |
| --- | --- | --- | --- | --- |
| price_band dirty inserts, paced | 262 | **209** (0.80 ×) | ≤ 0.85 × pre | yes |
| price_band dirty inserts, closed loop | 612 | 2 618 (4.28 ×) | ≤ 0.85 × pre | **no** |
| price_band dirty inserts per price_stock operation, closed loop | 0.226 | 0.119 (0.52 ×) | reported | |
| price_band unchanged skips, paced / closed loop | — | 62 / 869 | reported | |
| brand, category, color, size, material dirty inserts | 0 | 0 in every post run | 0 in every post run | yes |
| index work per commit, paced (applies, nodes, containers) | 2.17, 0.23, 0.06 | 2.17, 0.19, 0.05 | reported | |

- **Paced, where both sides do the same work** (1 055 price_stock operations in every run),
  the dirty inserts fall to 0.80 × (cost model ≈ 0.74 ×: 26 % of price changes keep their
  band). Unchanged skips plus dirty inserts are 271 against pre's 262, as the model says.
- **The closed-loop miss.** The gate compares absolute counts, and the closed loop's counts
  scale with its throughput: post ran 22 087 price_stock operations against 2 707 (8.2 ×),
  because the facet stopped bounding the loop (above). Per price_stock operation the dirty
  inserts are 0.52 × pre, below the cost model's 0.74 ×; at 8 × the rate more price changes
  meet a row still in D, which neither side counts (likely, not measured separately). The rule does what ADR 0031
  says; the gate as written does not hold in a run whose work changed 8 ×, and it is
  recorded as missed, not moved. Phase 22's comparison (421–502 dirty inserts) was a closed
  loop at a nearly equal rate, which is why the spec did not foresee it.

### The selectivity sweep (exit 3)

Per table, sweep and point: the automatic choice's p50 over the fastest forced path's
(`auto/fastest`, the gate, ≤ 1.25 ×) and the forced path the automatic choice took over the
other forced path (`partner/other`: at most 1 means the automatic choice took the faster
path). Medians of three post runs; no line in any run says `ABOVE` (the largest single
`auto/fastest` is 1.073 ×, row with projection, lookup, 0.1 %).

**Row table** (gated; alternative the row scan; automatic `Index`, `Bitmap`, `Fetch` at every
point):

| Point | Lookup auto/fastest | partner/other | Counts auto/fastest | partner/other | Counts + residual auto/fastest | partner/other |
| --- | --- | --- | --- | --- | --- | --- |
| 0.1 % | 1.002 | 0.002 | 1.001 | 0.002 | 1.006 | 0.002 |
| 1 % | 1.004 | 0.024 | 0.996 | 0.004 | 0.992 | 0.019 |
| 3 % | 1.006 | 0.069 | 1.006 | 0.010 | 0.995 | 0.058 |
| 7 % | 0.989 | 0.338 | 1.001 | 0.001 | 0.998 | 0.315 |
| 15 % | 0.988 | 0.439 | 0.999 | 0.001 | 0.992 | 0.409 |
| 25 % | 0.997 | 0.547 | 0.993 | 0.001 | 1.000 | 0.486 |
| 50 % | 1.006 | 0.790 | 0.988 | 0.001 | 1.007 | 0.672 |

**Column-primary table** (gated; alternative the table-columns scan; automatic `Index` /
`Fetch` at 0.1 %, `TableColumns` / `Scan` from 1 %, `Bitmap` counts at every point):

| Point | Lookup auto/fastest | partner/other | Counts auto/fastest | partner/other | Counts + residual auto/fastest | partner/other |
| --- | --- | --- | --- | --- | --- | --- |
| 0.1 % | 0.999 | 0.019 | 1.002 | 0.010 | 0.990 | 0.006 |
| 1 % | 1.000 | 0.418 | 0.999 | 0.024 | 1.007 | 0.585 |
| 3 % | 0.998 | 0.385 | 1.001 | 0.053 | 1.002 | 0.466 |
| 7 % | 1.001 | 0.359 | 0.978 | 0.006 | 1.002 | 0.410 |
| 15 % | 0.999 | 0.345 | 1.025 | 0.005 | 0.999 | 0.338 |
| 25 % | 0.995 | 0.328 | 1.032 | 0.004 | 1.001 | 0.285 |
| 50 % | 0.991 | 0.306 | 1.016 | 0.004 | 1.002 | 0.201 |

**Row table with a projection** (reported; the row fraction, since the bitmap scan fetches
from the projection; automatic `Index`, `Bitmap`, `Fetch` at every point):

| Point | Lookup auto/fastest | partner/other | Counts auto/fastest | partner/other | Counts + residual auto/fastest | partner/other |
| --- | --- | --- | --- | --- | --- | --- |
| 0.1 % | 1.012 | 0.027 | 1.003 | 0.002 | 1.013 | 0.002 |
| 1 % | 0.992 | 0.161 | 1.005 | 0.004 | 1.000 | 0.021 |
| 3 % | 0.989 | 0.366 | 1.001 | 0.009 | 1.004 | 0.057 |
| 7 % | 0.999 | 0.509 | 0.999 | 0.001 | 0.998 | 0.323 |
| 15 % | 1.000 | 0.620 | 0.986 | 0.001 | 1.002 | 0.407 |
| 25 % | 1.000 | 0.683 | 1.022 | 0.001 | 1.004 | 0.489 |
| 50 % | 1.002 | 0.786 | 0.997 | 0.001 | 0.999 | 0.661 |

`partner/other` is below 1 at every point of every table: the automatic choice took the faster
forced path everywhere, including the 50 % row point that the spec expected might miss with
the default fraction 0.3 (item 9 set 0.7 from the pre crossovers, spec note 11).

**Forced crossovers against pre and the cost model** (the same in all three post runs):

| Table | Sweep | Pre (forced bitmap vs scan) | Post (forced bitmap or fetch vs scan) | Cost model |
| --- | --- | --- | --- | --- |
| row | lookup | bitmap faster through 50 % | bitmap faster through 50 % | ≈ 40–60 % |
| row | counts + residual | bitmap faster through 50 % | fetch faster through 50 % | as the lookup |
| row | counts | bitmap faster through 50 % (group-by) | `Bitmap` faster at every point (0.6–8 ms against ≈ 0.83 s) | every point |
| column | lookup | between 0.1 and 1 % | between 0.1 and 1 % | ≈ 8–15 % (cached) |
| column | counts + residual | between 0.1 and 1 % | between 0.1 and 1 % | as the lookup |
| column | counts | between 0.1 and 1 % (group-by) | `Bitmap` faster at every point (0.6–8 ms against ≈ 0.15 s) | every point |
| row + projection | every sweep | bitmap faster through 50 % | bitmap or fetch faster through 50 % | column path's |

- The column-primary crossover lies at the block cache's capacity for that table, not at
  the cost model's cached figure (item 0b's review, P2 decision log row 20): from 1 % every
  bitmap pass misses all 5 445 of the table's blocks. The row tables cross above 50 %.
- The counts sweeps' pre figures are the group-by query on the planner's forced paths (the
  pre code had no facet call); post measures `rizzdb_query::facets`. The `Bitmap` counts path
  reads no rows and is 100–1 000 × faster than either pre path.
- **Measurement note, the forced lookup figures.** Post's timed lookup passes include
  turning the result into rows (`ResultSet::to_rows`), which pre's did not, so every post
  lookup path pays about 0.1–0.3 µs a result row more: the row table's bitmap lookup at
  50 % is 681 against 568 ms, the projection's bitmap and scan 68 and 86 against 27 and 48
  ms, the table-columns scan 340 against 183 ms. The cost falls on every path of a point
  alike, so it compresses ratios toward 1 but does not change their side: `partner/other`
  stays below 1 wherever it is, and the crossovers are unchanged. The forced lookup figures
  are therefore not compared with pre in absolute terms. Fixing the harness (timing
  `execute` alone, as pre) is left to the next use of `facet-sel`.
- The estimate's cost per call is 0.6–1.0 µs on the gateway (the lines' `estimate`), at most
  0.1 % of the fastest path at any point.

## No regression (exits 5 and 7)

| | Pre | Post | Criterion | Met |
| --- | --- | --- | --- | --- |
| `lsm-reads` point by key, cold p50 | 11.45 µs | 11.49 µs (1.00 ×) | ≤ 1.05 × pre | yes |
| `lsm-reads` point by key, warm p50 | 4.21 µs | 4.40 µs (1.045 ×) | ≤ 1.05 × pre | yes |
| `lsm-reads` key range of 100, blocks per op | 4.27 | 4.27 | ≤ pre + 0.5 | yes |
| index point `(category, id)`, warm p50 | 8.18 µs | 7.97 µs (0.97 ×) | ≤ 1.1 × | yes |
| index 100 rows of a category, warm p50 | 97.3 µs | 98.0 µs (1.01 ×) | ≤ 1.1 × | yes |
| index 100 entries of a category, warm p50 | 40.6 µs | 41.2 µs (1.02 ×) | ≤ 1.1 × | yes |
| index first entry of a category, warm p50 | 3.44 µs | 3.33 µs (0.97 ×) | ≤ 1.1 × | yes |
| `latency --storage lsm`, commit p50 | 41.7 µs | 32.5 µs (0.78 ×) | ≤ 1.1 × pre | yes |
| `explain` of Q1–Q3 | | unchanged (golden test) | unchanged | yes |

- **Warm point by key passes at the edge.** The post runs are 4.14, 4.56 and 4.40 µs, the
  pre runs 4.21, 5.00 and 4.06 µs; the median ratio is 1.045 ×. Phase 24 does not touch the
  point path; the spread is the runs'. Point by `RowId` warm 1.80 → 1.87 µs, cold 8.75 →
  8.58 µs (reported).
- **Commit p50 fell** (0.78 ×, all three post runs 32.4–33.5 µs against 41.4–41.9 µs). The
  reason was not investigated; dirty on change removes index work from commits whose
  indexed values do not change, which fits. The same runs' `index facet count` p50 fell
  from 311 to 257 µs; the checkpoint p50 rose from 0.42 to 0.87 ms (5 checkpoints a run,
  reported).
- **Analytics** (not re-run on the gateway, decision 11): the e-shop's analytics thread p50
  117 against 127 ms paced and 242 against 276 ms closed loop.

## The fixed per-query cost (exit 5, measured only)

`lsm-reads`, LSM warm (cold in brackets), medians of three:

| Kind | Pre | Post | Post / pre | Criterion | Met |
| --- | --- | --- | --- | --- | --- |
| query point by key | 7.58 µs (14.5) | 7.36 µs (14.3) | 0.97 × | ≤ 1.1 × | yes |
| query first entry of a category | 6.34 µs (6.37) | 6.18 µs (6.25) | 0.98 × | ≤ 1.1 × | yes |
| query point by key, bitmap copy | 7.00 µs (14.2) | 7.05 µs (14.0) | 1.01 × | ≤ 1.1 × | yes |
| plan only | 1.47 µs (1.48) | 1.46 µs (1.48) | 0.99 × | ≤ 1.1 × | yes |
| query point by key: plan + run | 7.47 µs | 7.50 µs | 1.00 × | reported | |
| query point by key: plan / run | 1.34 / 5.68 µs | 1.30 / 5.76 µs | 0.97 / 1.01 × | reported | |

Against the direct calls of the same post runs: query point by key 7.36 µs against point by
key 4.40 µs (+2.96 µs, 1.67 ×); query first entry 6.18 µs against the direct
`index_range_keep` 3.33 µs (+2.86 µs, 1.86 ×); the plan is 1.3 µs of either and the rest is
binding, the row build and the result's columns. The bitmap copy's point query costs the same
as the plain one (1.01 ×), so the bitmap estimate never runs where the primary-key rule
answers (exit 3's counter test). These are the end-of-P2 review's P3 inputs.

**Phase 23's carried miss.** Paced history p50 (service time) is 197 µs post against Phase
24's pre 313 µs and Phase 23's post 396 µs; against Phase 23's pre (184 µs, `d999aa9`) it is
1.07 ×. The light-customer history query still goes through the planner (decision 14: the
fixed cost is not reduced here); the drop comes from the facet no longer occupying the four
vCPUs the paced operations share. The miss stays open until Phase 25 and P3, as decision
log row 18 records.

## Correctness (exits 2, 3 and 6)

The full definition of done, including loom and `RIZZDB_LSM_TINY`, passed on `412cd30` (the
measured commit adds only the decision-log rows): 1 101 of 1 101 tests, and again with tiny
LSM settings. It includes:

- exit 2's filtered-count property and counter tests on three storages
  (`crates/rizzdb-txn/tests/facets.rs`), with `rows_fetched = |R − W|` exactly;
- exit 3's planner property test, the rule tests, the known limits, the facet-path
  equality test against an oracle with its own three-valued evaluator, and the automatic
  `Fetch` on a column-primary table (`crates/rizzdb-query/tests/`);
- exit 6's model differential with `FacetCounts` and `BitmapQuery` ops over `items(category)`,
  `lines(sku)` and `lines(day)`, and the loom same-value prune variant.

The crash loop's filtered-count check after every recovery ran a 1 200-run local
`release-checked` campaign (200 seeds per storage, sync and 50 % async; spec note 8), all
passing. One tiny-settings run failed once in `checkpoints_flushes_and_compactions_run_concurrently`
(a reopen that wrote no manifest keeping retired runs as orphans, as recovery specifies);
the coordinator's `2d7abd5` fixed the test, and item 9's review narrowed it (note 12).
Review rounds after items 0a–2, 6a–6c, 7–8b and 9–10 were resolved in `eba6f9d`, `1746700`,
`321f2f0`, `9e433d0` and `412cd30`.

## Cost

Six gateway runs (`p24-pre-1..3`, `p24-post-1..3`): 14.6–14.8 minutes each pre and 16.6–17.1
minutes post from the run log's start to its finish (build 56–58 s; `facet-sel` 4:36–4:44 pre
and 6:30–6:48 post, its peak RSS 1.83–1.87 GB), 95 minutes in all. At Phase 23's rate (about
$2.5 for six runs of about 25 minutes, ≈ $1 an hour) that is about $1.6, about $1.8 with the
instances' start and stop. The spec estimated $1.5–1.8; no repeat was needed (7 662 paced
facet and 4 271 history samples, both above 2 000).


**Correction (2026-11-18):** this figure was an estimate at about $1 an hour of machine time, never checked against billing. The billing console of `jsedlacek-nexdb-bench` shows Compute Engine at 45.4 Kč (about $2) for all P2 gateway runs through 2026-11-17, about 35 runs, so a run costs about 1.3 Kč (about $0.06) and this phase's runs cost roughly a seventh of the figure above (decision log row 25).
