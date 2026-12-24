# Phase 24b results — facet indexes over several columns, numeric bands

- **Commits measured:**
  - pre: `4e9fcd797864085d486247f3f101493714f67a38` (item 0: the pre e-shop with `stock_band`,
    `f_stock_band` and the in-stock selection, the per-operation report lines, the
    `facet_root_captures` counter, and the `facet-sel` harness fix that times the engine
    call only);
  - post: `2574915a8ca96be788a7ca869e0176d7978ca6f4` (items 1–10 and every review fix: one
    `products_facets` index over seven positions, `price` and `stock` banded, the derived
    columns dropped, and `facet-sel --multi`).
- **Host:** GCE `c3-standard-4-lssd` Spot, us-central1-a, through the bench gateway. Pre ran
  suite `facets`; post ran `facets-multi`, which is `facets` plus a sixth command
  `facet-sel --multi` (spec exit 6, review round 1 M7). The commands are `lsm-reads --rows
  1000000 --ops 20000`, `latency --seconds 60 --storage lsm`, `eshop` closed loop,
  `eshop --rate 180 --seconds 120` and `facet-sel --rows 1000000 --iterations 5`.
- **Runs:** `p24b-pre-1..3` and `p24b-post-1..3`, all status `ok`. Figures are medians of
  three against medians of three; the deterministic lines are given for each post run. Raw
  outputs: [`raw/`](../../experiments/raw/).
- **Kernel:** `6.1.0-56-cloud-amd64` in all six runs, so no control run was needed.

## Headline

| Exit | Gate | Pre | Post | Met |
| --- | --- | --- | --- | --- |
| 5 | facet roots captured/op exactly 1.0 in every post run | 5.990 | 1.000, 1.000, 1.000 | yes |
| 5 | index apply/commit, post mean ≤ 0.2 × pre | 2.52 | 0.36 (0.143 ×) in every run | yes |
| 5 | facet rows fetched/op, post mean ≤ 1.1 × pre + 0.5 | 3.5 | 3.5 in every run | yes |
| 5 | price-position dirty inserts per price change ≤ 1.1 × pre (paced) | 0.4300 | 0.4300 (1.00 ×) | yes |
| 5 | stock-position dirty inserts per stock-changing commit ≤ 0.05 in every post run, and ≤ 1.1 × pre + 0.005 | 0.0144 | 0.0144 in every run | yes |
| 5 | brand, category, color, size, material: 0 dirty inserts in every post run | 0 | 0 | yes |
| 5 | paced facet p50 ≤ 1.1 × pre (service time) | 934.2 µs | 943.7 µs (1.010 ×) | yes |
| 5 | paced facet p99 ≤ 1.25 × pre | 5.97 ms | 5.95 ms (0.996 ×) | yes |
| 5 | paced facet_global p50 ≤ 1.1 × pre | 34.4 µs | 39.1 µs (1.135 ×) | **no** |
| 5 | paced checkout / cart / price_stock p50 ≤ 1.1 × | 643.1 / 470.8 / 492.3 µs | 637.9 / 471.8 / 487.2 µs (0.992 / 1.002 / 0.990 ×) | yes |
| 5 | paced history p50 ≤ 1.1 × | 210.2 µs | 220.3 µs (1.048 ×) | yes |
| 5 | closed-loop ops/s ≥ 0.95 × pre | 3 666 | 3 597 (0.981 ×) | yes |
| 5 | closed-loop facet p99 ≤ 338 ms in every post run | 14.3 ms | 14.9, 14.8, 14.8 ms | yes |
| 6 | `facet-sel` automatic p50 ≤ 1.25 × the fastest forced path, every point, row and column-primary tables, every post run, with and without `--multi` | | largest single value 1.029 × (without), 1.026 × (with) | yes |
| 6 | forced `Bitmap` counts p50 ≤ 1.15 × pre at every point, both variants | | 0.949–0.996 × (without), 0.960–0.996 × (with) | yes |
| 6 | forced bitmap lookup p50 ≤ 1.15 × pre at every point, without `--multi` | | 0.951–1.086 ×, except row 1 %: **1.196 ×** | **no** (one point) |
| 6 | forced bitmap lookup p50 ≤ 1.15 × pre at every point, with `--multi` | | 0.775–1.109 × | yes |
| 8 | `lsm-reads` point by key cold / warm p50 ≤ 1.05 × pre | 11.14 / 4.16 µs | 10.99 / 3.78 µs (0.986 / 0.909 ×) | yes |
| 8 | key range of 100, blocks per op ≤ pre + 0.5 | 4.276 | 4.267 | yes |
| 8 | Phase 23 index kinds, warm p50 ≤ 1.1 × | | 0.943–0.996 × | yes |
| 8 | Phase 24 fixed-cost kinds, warm p50 ≤ 1.1 × | | 0.941–1.008 × | yes |
| 8 | `latency --storage lsm` commit p50 ≤ 1.1 × | 33.74 µs | 33.51 µs (0.993 ×) | yes |
| 8 | `explain` of Q1–Q3 unchanged | | golden test passes at the measured commit | yes |

Two gates are missed. The paced `facet_global` p50 is 1.135 × pre, against ≤ 1.1 ×. The
forced bitmap lookup on the row table at the 1 % point is 1.196 × pre without `--multi`,
against ≤ 1.15 ×. Both are below, with what the runs show about them. Everything else met.

## The e-shop (exit 5)

### Deterministic lines, every post run

The paced run's work is identical in pre and post (7 662 facet, 4 271 history, 1 055
price_stock samples in every run, 486 price changes and 2 564 stock-changing commits), and so
are its counters run to run.

| Line | Pre (each run) | Post run 1 | Post run 2 | Post run 3 | Gate | Met |
| --- | --- | --- | --- | --- | --- | --- |
| facet roots captured/op, paced | 5.990 | 1.000 | 1.000 | 1.000 | exactly 1.0 | yes |
| facet roots captured/op, closed loop | 6.000 | 1.000 | 1.000 | 1.000 | exactly 1.0 | yes |
| index apply/commit (applies), paced | 2.52 | 0.36 | 0.36 | 0.36 | ≤ 0.2 × pre (0.504) | yes |
| index apply/commit (applies), closed loop | 2.22–2.23 | 0.32 | 0.32 | 0.32 | ≤ 0.2 × pre | yes |
| index nodes, containers per commit, paced | 0.23, 0.06 | 0.23, 0.06 | 0.23, 0.06 | 0.23, 0.06 | reported | |
| facet rows fetched/op, paced (max) | 3.5 (39) | 3.5 (39) | 3.5 (39) | 3.5 (39) | ≤ 1.1 × pre + 0.5 (4.35) | yes |
| facet rows fetched/op, closed loop | 47.9, 48.2, 48.8 | 47.5 | 47.2 | 48.3 | ≤ 1.1 × pre + 0.5 | yes |
| facet `NotCovered` fallbacks | 0 | 0 of 7 662 | 0 of 7 662 | 0 of 7 662 | reported | |

`index apply/commit` fell to 0.143 × (cost model 1/7 ≈ 0.14): a products commit applies one
index instead of seven. The cost model's 0.36 products commits per commit is exactly the post
figure.

### Per operation, paced at 180 ops/s

| Line | Pre | Post | Gate | Met |
| --- | --- | --- | --- | --- |
| price-position (pre `f_price_band`) dirty inserts per price change | 0.4300 (209 of 486) | 0.4300 (209 of 486) | ≤ 1.1 × pre | yes |
| stock-position (pre `f_stock_band`) dirty inserts per stock-changing commit | 0.0144 (37 of 2 564) | 0.0144 (37 of 2 564) | ≤ 0.05; ≤ 1.1 × pre + 0.005 | yes |
| brand, category, color, size, material dirty inserts | 0 | 0 | 0 | yes |
| `wal bytes/commit` | 209 | 200 (0.957 ×) | reported (decision 11) | |
| closed loop: price-position dirty inserts per price change | 0.2485 | 0.2479 | reported | |
| closed loop: stock-position per stock-changing commit | 0.0083 | 0.0083 | reported | |
| closed loop: `wal bytes/commit` | 188 | 180 (0.957 ×) | reported | |

The WAL fell to 0.957 × (cost model 0.95–0.98 ×). Post's `products` rows are two `Int64`
slots shorter, and each price and stock patch has one slot instead of two (11 bytes less a
patch, item 10's patch-size test).

### Reading the dirty-insert lines (review of items 9–10, M2)

The post report adds per position the change ratio, the prune installs and the rows they
cleaned (`facet change ratio per position`, `facet prune installs per position`, `facet
positions json`):

| | Paced, every post run | Closed loop, post runs |
| --- | --- | --- |
| price position: dirty inserts, unchanged skips | 209, 62 | 2 561–2 613, 848–868 |
| price position: change ratio | 0.7712 | 0.7501–0.7512 |
| stock position: dirty inserts, unchanged skips | 37, 6 040 | 329–339, 88 652–91 139 |
| stock position: change ratio | 0.0061 | 0.0037 |
| prune installs, rows cleaned, every position | 0, 0 | 0, 0 |

**No prune ran in any measured window**, paced or closed loop. D only grows during a run
(the largest D seen is 234 rows paced and about 3 000 closed loop, far below the size trigger
of max(4 096, rows / 8)). Prune cadence therefore did not distort the comparison: neither
side pruned. But it also means the gate measures less than its name suggests:

- A row enters D once and stays. `dirty inserts` counts the rows whose band changed at least
  once since the run's start, not the band crossings. A later price change of a row already
  in D is neither an insert nor a skip; the change ratio's denominator (271 paced) counts only
  the comparisons of rows outside D.
- So the price line is 209 of 486 in both shapes **by construction**: pre compares the stored
  `price_band`, post compares the band of `price`, under the same bounds, on a deterministic
  workload, with no prune in either. The equal counts (209 and 37, and the 62 and 6 040
  skips) show that the banded position makes exactly pre's decisions. They do not show a
  difference between the shapes, and the gate (≤ 1.1 ×) cannot fail on this workload.
- The cost model's figure (≈ 0.20 per change, from `p24-post`) assumed rows leave D between
  changes. In this window they do not, which is why both sides read 0.43.

The stock line is the same in form: the 37 rows are those whose stock crossed the bound 1
(a restock of an out-of-stock product, or a decrement to 0) for the first time in the run.

### Latency, paced (service time from execution start)

| | Pre | Post | × | Gate | Met |
| --- | --- | --- | --- | --- | --- |
| facet p50 | 934.2 µs | 943.7 µs | 1.010 | ≤ 1.1 × | yes |
| facet p99 | 5 972 µs | 5 950 µs | 0.996 | ≤ 1.25 × | yes |
| facet_global p50 | 34.4 µs | 39.1 µs | 1.135 | ≤ 1.1 × | **no** |
| checkout p50 | 643.1 µs | 637.9 µs | 0.992 | ≤ 1.1 × | yes |
| cart p50 | 470.8 µs | 471.8 µs | 1.002 | ≤ 1.1 × | yes |
| price_stock p50 | 492.3 µs | 487.2 µs | 0.990 | ≤ 1.1 × | yes |
| history p50 | 210.2 µs | 220.3 µs | 1.048 | ≤ 1.1 × | yes |
| facet_global p99 | 61.9 µs | 67.7 µs | 1.094 | reported | |
| checkout / cart / price_stock p99 | 1.17 / 0.87 / 0.86 ms | 0.97 / 0.67 / 0.74 ms | 0.83 / 0.77 / 0.87 | reported | |
| history p99 | 1.59 ms | 1.60 ms | 1.006 | reported | |
| analytics thread p50 | 118.6 ms | 117.2 ms | 0.988 | reported | |

From the scheduled start, the p50s are 1.009 (facet), 1.063 (facet_global), 0.992, 1.005,
0.991 (checkout, cart, price_stock) and 1.040 × (history).

**The facet_global miss.** Per run, pre is 35.4, 34.4 and 29.6 µs and post 39.1, 45.4 and
31.8 µs; the closed loop's facet_global p50 is 17.0 against 18.0 µs (1.06 ×). The operation
is one `facet_counts_filtered` of one counted column with no filter and no selection, and one
root capture in both shapes, with the same rows and the same root size. What differs is the
definition the request validates: one position of a seven-position index, whose definition
the plan clones (two `Bands` vectors among its positions) and whose positions the plan maps.
That is plausible for a few microseconds on a 35 µs operation, but it was not measured
separately. The cost model said 1.0 ×; the gate is recorded as missed, not moved. The facet
operation itself, which is what Phase 24b changed, is 1.010 × at p50 and 0.996 × at p99.

### Closed loop, 120 s

| | Pre | Post | Gate | Met |
| --- | --- | --- | --- | --- |
| ops/s | 3 666 | 3 597 (0.981 ×) | ≥ 0.95 × pre | yes |
| facet p99 | 14.3 ms | 14.9, 14.8, 14.8 ms | ≤ 338 ms in every post run | yes |
| facet p50 | 1.30 ms | 1.29 ms | reported | |
| commits/s | 1 344 | 1 319 | reported | |
| checkout / cart / price_stock p50 | 1.25 / 2.43 / 2.25 ms | 1.28 / 2.47 / 2.32 ms | reported | |
| history p50 | 213 µs | 219 µs | reported | |

### Reported (exit 5)

| | Pre | Post |
| --- | --- | --- |
| e-shop load time (index builds: seven scans, or one) | 32.5 s | 27.7 s (0.85 ×) |
| index representation bytes after the paced run (facet indexes plus the ordered `orders_customer_created`) | 9 324 268 | 9 324 884 (+616 bytes) |
| in-stock fraction (cost model ≈ 0.9) | 0.8995 | 0.8995 |
| paced facet samples | 7 662 | 7 662 |

The seven single-column indexes and the one seven-position index hold the same bitmaps, so
their bytes are equal to within the root's position slice.

## The selectivity sweep (exit 6)

The harness times the engine call only (item 0), so post and pre absolute figures compare.
Every run's crossover lines say `auto above 1.25x the fastest at: none` on every table and
sweep, in both variants. The automatic choice took the same path as pre at every point:
`Index`, `Bitmap` and `Fetch` everywhere on the row tables; on the column-primary table,
`Index` and `Fetch` at 0.1 %, `TableColumns` and `Scan` from 1 %, and `Bitmap` counts
everywhere.

**Row table (gated)**, `auto/fastest` (median of three; the largest single run in brackets),
without and with `--multi`:

| Point | Lookup | Lookup `--multi` | Counts | Counts `--multi` | Counts + residual | Counts + residual `--multi` |
| --- | --- | --- | --- | --- | --- | --- |
| 0.1 % | 1.013 (1.017) | 1.008 (1.012) | 0.994 (0.999) | 1.001 (1.003) | 1.005 (1.010) | 1.000 (1.017) |
| 1 % | 1.000 (1.001) | 0.994 (1.001) | 0.998 (1.000) | 1.000 (1.003) | 0.985 (0.994) | 0.999 (0.999) |
| 3 % | 1.005 (1.010) | 0.964 (0.986) | 0.998 (1.001) | 0.999 (1.000) | 0.997 (1.020) | 0.998 (1.026) |
| 7 % | 1.008 (1.008) | 1.004 (1.008) | 0.987 (0.995) | 1.008 (1.019) | 0.992 (1.029) | 1.001 (1.005) |
| 15 % | 0.992 (1.000) | 0.993 (0.997) | 1.002 (1.013) | 1.003 (1.004) | 1.003 (1.015) | 0.994 (1.003) |
| 25 % | 0.999 (1.004) | 0.998 (1.002) | 0.991 (1.003) | 0.998 (1.001) | 0.990 (1.006) | 0.997 (1.003) |
| 50 % | 1.001 (1.002) | 1.002 (1.013) | 1.012 (1.017) | 0.992 (0.996) | 1.000 (1.001) | 1.005 (1.007) |

**Column-primary table (gated)**:

| Point | Lookup | Lookup `--multi` | Counts | Counts `--multi` | Counts + residual | Counts + residual `--multi` |
| --- | --- | --- | --- | --- | --- | --- |
| 0.1 % | 1.006 (1.007) | 0.998 (1.010) | 1.002 (1.004) | 0.992 (1.001) | 1.006 (1.007) | 0.990 (1.003) |
| 1 % | 1.001 (1.001) | 0.999 (1.002) | 0.997 (1.001) | 1.001 (1.008) | 1.001 (1.010) | 1.002 (1.003) |
| 3 % | 1.001 (1.002) | 1.001 (1.004) | 1.001 (1.006) | 0.999 (1.006) | 1.001 (1.003) | 0.999 (1.002) |
| 7 % | 1.001 (1.004) | 1.000 (1.003) | 0.984 (1.002) | 0.989 (0.993) | 1.004 (1.005) | 1.011 (1.012) |
| 15 % | 1.000 (1.001) | 1.003 (1.005) | 0.995 (1.010) | 0.993 (1.026) | 0.991 (1.001) | 1.002 (1.008) |
| 25 % | 0.993 (1.005) | 1.001 (1.007) | 1.011 (1.017) | 0.993 (1.005) | 1.008 (1.008) | 0.996 (1.007) |
| 50 % | 1.003 (1.020) | 0.999 (1.005) | 0.993 (1.001) | 0.994 (1.007) | 0.998 (1.004) | 1.002 (1.008) |

**Row table with a projection (reported)**:

| Point | Lookup | Lookup `--multi` | Counts | Counts `--multi` | Counts + residual | Counts + residual `--multi` |
| --- | --- | --- | --- | --- | --- | --- |
| 0.1 % | 1.027 (1.064) | 0.956 (1.043) | 1.000 (1.003) | 0.999 (0.999) | 0.997 (1.004) | 1.005 (1.013) |
| 1 % | 1.007 (1.015) | 0.999 (1.005) | 1.000 (1.002) | 1.000 (1.002) | 0.992 (0.997) | 0.992 (1.004) |
| 3 % | 1.004 (1.004) | 1.012 (1.014) | 0.997 (1.002) | 0.996 (1.008) | 0.997 (1.001) | 1.002 (1.008) |
| 7 % | 0.998 (1.004) | 0.996 (1.003) | 1.000 (1.009) | 0.996 (1.006) | 1.010 (1.011) | 1.005 (1.007) |
| 15 % | 0.999 (1.002) | 1.002 (1.003) | 0.994 (1.013) | 0.994 (1.009) | 0.998 (1.001) | 1.007 (1.009) |
| 25 % | 1.005 (1.006) | 1.001 (1.006) | 0.991 (1.013) | 1.020 (1.040) | 0.992 (1.007) | 0.999 (1.000) |
| 50 % | 1.001 (1.010) | 1.001 (1.004) | 0.993 (1.006) | 0.987 (1.002) | 1.010 (1.010) | 1.000 (1.003) |

**The forced bitmap path against pre** (forced `Bitmap` p50 of the lookup and of the counts,
medians of three, post / pre; gated at every point of the row and column-primary tables,
≤ 1.15 ×; the projection table reported):

| Table | Point | Lookup pre | Lookup post | × | Lookup `--multi` | × | Counts pre | Counts post | × | Counts `--multi` | × |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| row | 0.1 % | 1.17 ms | 1.17 ms | 0.999 | 1.15 ms | 0.981 | 1.49 ms | 1.47 ms | 0.985 | 1.46 ms | 0.979 |
| row | 1 % | 14.56 ms | 17.41 ms | **1.196** | 11.28 ms | 0.775 | 3.52 ms | 3.41 ms | 0.970 | 3.38 ms | 0.962 |
| row | 3 % | 45.36 ms | 43.96 ms | 0.969 | 49.10 ms | 1.082 | 8.06 ms | 8.03 ms | 0.996 | 7.98 ms | 0.991 |
| row | 7 % | 248.85 ms | 263.21 ms | 1.058 | 241.21 ms | 0.969 | 831 µs | 820 µs | 0.987 | 798 µs | 0.960 |
| row | 15 % | 327.16 ms | 338.02 ms | 1.033 | 310.26 ms | 0.948 | 868 µs | 848 µs | 0.977 | 841 µs | 0.968 |
| row | 25 % | 384.65 ms | 417.57 ms | 1.086 | 384.56 ms | 1.000 | 623 µs | 612 µs | 0.981 | 608 µs | 0.976 |
| row | 50 % | 541.76 ms | 543.81 ms | 1.004 | 536.78 ms | 0.991 | 625 µs | 606 µs | 0.971 | 615 µs | 0.985 |
| column | 0.1 % | 1.07 ms | 1.06 ms | 0.995 | 1.18 ms | 1.109 | 1.50 ms | 1.48 ms | 0.984 | 1.48 ms | 0.985 |
| column | 1 % | 321.32 ms | 315.83 ms | 0.983 | 321.64 ms | 1.001 | 3.51 ms | 3.36 ms | 0.959 | 3.40 ms | 0.969 |
| column | 3 % | 404.74 ms | 397.33 ms | 0.982 | 401.15 ms | 0.991 | 8.05 ms | 7.94 ms | 0.985 | 8.02 ms | 0.996 |
| column | 7 % | 459.38 ms | 447.92 ms | 0.975 | 449.77 ms | 0.979 | 817 µs | 814 µs | 0.996 | 807 µs | 0.987 |
| column | 15 % | 560.80 ms | 540.40 ms | 0.964 | 550.45 ms | 0.982 | 858 µs | 835 µs | 0.973 | 829 µs | 0.965 |
| column | 25 % | 687.73 ms | 654.05 ms | 0.951 | 678.44 ms | 0.986 | 637 µs | 622 µs | 0.976 | 614 µs | 0.964 |
| column | 50 % | 980.50 ms | 939.55 ms | 0.958 | 1017.47 ms | 1.038 | 652 µs | 618 µs | 0.949 | 628 µs | 0.964 |
| row + projection | 0.1 % | 97 µs | 96 µs | 0.987 | 105 µs | 1.074 | 1.47 ms | 1.46 ms | 0.992 | 1.47 ms | 0.997 |
| row + projection | 1 % | 822 µs | 835 µs | 1.016 | 844 µs | 1.027 | 3.48 ms | 3.38 ms | 0.971 | 3.37 ms | 0.969 |
| row + projection | 3 % | 1.90 ms | 1.91 ms | 1.009 | 1.90 ms | 1.003 | 8.05 ms | 8.00 ms | 0.995 | 8.04 ms | 0.999 |
| row + projection | 7 % | 4.09 ms | 4.03 ms | 0.986 | 4.01 ms | 0.982 | 847 µs | 800 µs | 0.944 | 809 µs | 0.955 |
| row + projection | 15 % | 9.17 ms | 8.08 ms | 0.881 | 7.98 ms | 0.870 | 842 µs | 838 µs | 0.996 | 850 µs | 1.010 |
| row + projection | 25 % | 13.87 ms | 13.14 ms | 0.948 | 12.90 ms | 0.930 | 628 µs | 608 µs | 0.968 | 601 µs | 0.956 |
| row + projection | 50 % | 26.48 ms | 26.17 ms | 0.988 | 26.16 ms | 0.988 | 619 µs | 600 µs | 0.969 | 612 µs | 0.990 |

**The forced lookup miss, row table at 1 %, without `--multi`.** The single runs are 16.81,
14.56 and 14.43 ms pre, 17.41, 18.82 and 14.57 ms post, and 15.32, 11.28 and 10.20 ms with
`--multi`. The variant with three single-column indexes is the pre index shape (position 0
of each index), and its lookup reads what pre's reads: the same 9 930 rows, about 6 120
values decoded, no block-cache misses. The `--multi` variant, which reads position 0 of a
three-position index, is 0.775 × at the same point. The spread of this point within each
variant (pre 14.4–16.8 ms, post 14.6–18.8 ms, `--multi` 10.2–15.3 ms) is larger than the
gate's 15 % margin. No other point on the gated tables is above 1.11 × in either variant.
The cost model said 1.0 ×. The point is recorded as missed, not re-run.

## No regression (exit 8)

`lsm-reads`, LSM storage, p50 (medians of three):

| Kind | Pre | Post | × | Criterion | Met |
| --- | --- | --- | --- | --- | --- |
| point by key, cold | 11.14 µs | 10.99 µs | 0.986 | ≤ 1.05 × | yes |
| point by key, warm | 4.16 µs | 3.78 µs | 0.909 | ≤ 1.05 × | yes |
| key range of 100, blocks per op | 4.276 | 4.267 | | ≤ pre + 0.5 | yes |
| index point `(category, id)`, warm | 7.76 µs | 7.33 µs | 0.944 | ≤ 1.1 × | yes |
| index 100 rows of a category, warm | 95.81 µs | 92.38 µs | 0.964 | ≤ 1.1 × | yes |
| index 100 entries of a category, warm | 41.07 µs | 40.92 µs | 0.996 | ≤ 1.1 × | yes |
| index first entry of a category, warm | 3.40 µs | 3.21 µs | 0.943 | ≤ 1.1 × | yes |
| query point by key, warm | 6.94 µs | 6.53 µs | 0.941 | ≤ 1.1 × | yes |
| query first entry of a category, warm | 6.31 µs | 6.25 µs | 0.989 | ≤ 1.1 × | yes |
| query point by key, bitmap copy, warm | 6.87 µs | 6.61 µs | 0.961 | ≤ 1.1 × | yes |
| plan only, warm | 1.43 µs | 1.44 µs | 1.008 | ≤ 1.1 × | yes |
| `latency --storage lsm`, single-row commit p50 | 33.74 µs | 33.51 µs | 0.993 | ≤ 1.1 × | yes |
| `explain` of Q1–Q3 | | unchanged (golden test) | | unchanged | yes |

The single runs of the commit p50 are 33.89, 31.60 and 33.74 µs pre and 33.82, 33.51 and
31.48 µs post. Point by key warm is 4.20, 4.16 and 3.67 µs pre and 3.78, 4.67 and 3.56 µs post.
Phase 24b does not touch these paths; the differences are within the runs' spread.

## Correctness (exit 7)

The full definition of done passed for every item and review round, including loom and
`RIZZDB_LSM_TINY`. The last one ran on `2574915`, the measured commit (spec, Implementation
notes). It includes:

- the model differential with the `lines` facet index (`sku` and four banded positions of
  four types, `CreateFacet` and `DropFacet`), counted over a fixed seed set, with no facet
  index read allowed to fall back to the scan;
- the cross-check of a banded seven-position index against seven single-column indexes over
  derived columns (equal D per position and equal counts after every commit and right after
  prunes);
- the loom two-position prune variant, with the reader between the old and the new `lower`.

The crash loop ran two local `release-checked` campaigns: 600 runs after item 6 (side updates
and deletes, the per-position loaded-equals-fresh-build check) and 1 200 runs after item 9
(200 seeds per storage, sync and 50 % async, the band-count check over `side_v`), with no
failures.

## Cost

Six gateway runs. Pre took 16.4–16.8 minutes from start to finish. Post took 22.4–23.1
minutes, because `facet-sel --multi` adds about 6.5 minutes (its peak RSS 1.85 GB, as
`facet-sel`'s). That is about 2 hours in all. At the billed rate of P2's gateway runs
(about 1.3 Kč, $0.06, a run; Phase 24's correction), the six runs cost well under $1.
