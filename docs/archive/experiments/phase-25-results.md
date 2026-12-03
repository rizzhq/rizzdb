# Phase 25 results — column format v2, vectorized scan; projections retired

## Part A (Phase 25a)

- **Commits measured:**
  - pre: `aba5f6915b20b18720cd5ea59b46e6a933f338b1` (item A0: the bench, the counters and the
    suites, on Phase 24b's engine), runs `p25-pre-1..3`;
  - post, before A10c: `bb6f342a4be7ba38423e76432e879c67372737fd` (items A0–A10b, the column
    fraction 0.02), runs `p25-post-1..3`;
  - post, after A10c: `eac3fe177288e986fc6a4801a21c96edb95d3ec3` (the batched column fetch and
    the column fraction 0.35, decision log row 33(b, c)), run `p25-post-5`;
  - 50 M lines: `p25-analytics-50m-1` at `bb6f342` (failed) and `p25-analytics-50m-2` at
    `1840cdec7bdebecf6dc6d347c3a26dc26f96a20e` (row 33(d)'s fixes: open-files limit, stall
    reason, the loader's executor and `gc()`, the own-write key set).
  - `p25-post-4` was launched with a wrong commit hash: its bootstrap failed and it left no data.
- **Host:** GCE `c3-standard-4-lssd` Spot, us-central1-a, through the bench gateway; suite
  `columns` (spec, ["Measurement"](../phases/phase-25-column-format-v2-and-projections-retired.md#measurement))
  and suite `analytics-50m`. Every run's status is `ok` except `p25-analytics-50m-1`
  (`partial`). Raw outputs: [`raw/`](../../experiments/raw/).
- **Kernel:** `6.1.0-56-cloud-amd64` in every run, so no control run was needed.
- **Which runs a gate reads.** A10c changed only the column-primary fetch path
  (`LsmAuthority::multi_get` with `Projection::Columns`) and the planner's
  `BITMAP_MAX_FRACTION_COLUMN`. Gates on those paths (exit 5's column-primary lookups, `Fetch`
  counts and automatic choice, and D4) are read from `p25-post-5`, a single run, as row 33(c)
  set. Every other gate is read from the medians of `p25-post-1..3`, with `p25-post-5` shown as
  a check. Where `p25-post-5` is given it is within the spread of `p25-post-1..3`, except
  where stated.
- Figures are medians of three against medians of three unless marked. Phase 24b's post
  medians are given for context where they exist.
- **Spend:** seven gateway launches (`p25-post-1..5` and the two 50 M runs), ≈ $0.4 at the
  spec's per-run rates. Not yet checked against billing.

### Headline

| Exit | Gate | Pre | Post | Met |
| --- | --- | --- | --- | --- |
| 1, 2, 7 | local tests, the model differential, the DoD and the crash campaigns | | see [Local exits](#local-exits-1-2-and-7) | yes (cuts recorded as cut) |
| 3 | Q2 warm ≤ 3 × DuckDB 1 thread, median of the three runs' ratios | 46 × | **2.73 ×** | yes |
| 3 | Q3 warm ≤ 3 × DuckDB 1 thread | 48 × | **3.02 ×** (3.04, 3.02, 3.01; `p25-post-5` 3.03) | **no** |
| 3 | results equal DuckDB's; Q1–Q3 counters exact, every post run | | equal; every counter exact | yes |
| 4 | paced analytics p50 ≤ 0.3 × pre | 120.9 ms | 14.0 ms (0.116 ×) | yes |
| 4 | analytics `(rows_bulk + rows_skipped) / rows_examined` ≥ 0.9, every post run | 0.0000 | 0.9944 in every run | yes |
| 4 | paced checkout, cart, price_stock, facet, facet_global, history p50 ≤ 1.1 × | | 0.864–0.943 × | yes |
| 4 | paced facet p99 ≤ 1.25 × | 6.19 ms | 5.75 ms (0.928 ×) | yes |
| 4 | closed-loop ops/s ≥ 0.95 ×; facet p99 ≤ 338 ms every run | 3 507 | 3 675 (1.048 ×); 14.7–14.9 ms | yes |
| 5 | column forced bitmap lookup ≤ 0.25 × pre at 1–50 %, ≤ 0.5 × at 0.1 % | | 0.002–0.027 ×; 0.150 × (`p25-post-5`) | yes |
| 5 | column forced table-columns lookup ≤ 0.5 × pre, every point | | 0.064–0.197 × | yes |
| 5 | column forced `Bitmap` counts ≤ 1.15 × pre, every point | | 0.964–0.995 × | yes |
| 5 | row table forced bitmap / fetch and scan ≤ 1.15 × pre, every point | | 0.869–1.058 × | yes |
| 5 | automatic ≤ 1.25 × the fastest forced path, every point, row and column tables, every post run | | column lookup at 50 %: **1.436 ×** (`p25-post-5`); row counts+residual at 1 %: **1.327 ×** (`p25-post-2` only) | **no** (two points) |
| 5 | **D4's precondition:** column lookup ≤ 3 × the projection's at 0.1, 1, 3 % | | 1.66 ×, 0.86 ×, 0.92 × (`p25-post-5`) | **yes** |
| 6 | paced facet_global p50 ≤ 1.1 × pre; row 27(a): ≤ 37.8 µs | 39.1 µs | 34.9 µs (0.893 ×) | yes; row 27(a) closed |
| 6 | row 27(b): `p25-pre` median at the 1 % row lookup ≤ 16.74 ms | 15.85 ms | (post side: exit 5) | yes; row 27(b) closed |
| 8 | `lsm-reads` LSM point by key cold / warm ≤ 1.05 × | 12.04 / 4.61 µs | 11.37 / 4.23 µs (0.944 / 0.917 ×) | yes |
| 8 | key range of 100, blocks per op ≤ pre + 0.5 | 4.267 | 4.267 | yes |
| 8 | Phase 23 index and Phase 24 fixed-cost kinds, warm ≤ 1.1 × | | 0.900–1.041 × | yes |
| 8 | column-primary point by key warm ≤ 1.1 × | 23.67 µs | 6.35 µs (0.268 ×) | yes |
| 8 | `latency --representations index` commit p50 ≤ 1.1 × | 32.07 µs | 29.42 µs (0.917 ×) | yes |
| 8 | `explain` of Q1–Q3 unchanged | | `analytics_plans_are_unchanged` passes | yes |
| 9 | 50 M lines against DuckDB (reported) | | see [exit 9](#duckdb-at-50-m-lines-exit-9) | reported |

Three gates are missed: Q3 at 3.02 × DuckDB, and the automatic choice at two points. All three
are recorded below and in decision log row 34. D4's precondition is met, so Phase 25b's
precondition holds and item B1 may start.

### Analytics at 10 M lines (exit 3)

`eshop-analytics --lines 10000000` with the DuckDB side in the same run. RizzDB warm is the
median of 5 warm runs; DuckDB warm is the median of its three rounds. DuckDB prints run times
in whole milliseconds. Each ratio is taken within one run.

| Query | Pre warm / cold | Post warm / cold | DuckDB 1 thread warm / cold | DuckDB 4 threads warm / cold | Post ÷ DuckDB 1 thread, per run | Median | Gate |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Q1 | 1.162 / 1.215 s | 58.8 / 140.5 ms | 10 / 70 ms | 5 / 46 ms | 5.29, 5.91, 5.88 (`-5`: 5.33) | 5.88 × | reported |
| Q2 | 1.655 / 1.671 s | 98.4 / 162.6 ms | 36 / 64 ms | 17 / 29 ms | 2.69, 2.73, 2.73 (`-5`: 2.79) | **2.73 ×** | ≤ 3 ×: met |
| Q3 | 1.583 / 1.584 s | 99.7 / 173.4 ms | 33 / 49 ms | 16 / 20 ms | 3.04, 3.02, 3.01 (`-5`: 3.03) | **3.02 ×** | ≤ 3 ×: **missed** |

- **Against A10's lines.** Q2 at 2.73 × is above the 2.6 × lever line and below the 2.8 ×
  escalation line. **Q3 at 3.02 × is above the 2.8 × escalation line and above the 3 × gate.**
  Locally, row 32(b) settled both lines after A10b: Q2 2.66 ×, Q3 2.34 × against DuckDB measured
  the same day. So no escalation was due before `p25-post-1`. On GCP, RizzDB's Q2 is 98 ms
  (local 89 ms) and Q3 is 100 ms (local 76 ms), while DuckDB's Q2 and Q3 are 36 and 33 ms
  (local 33.4 and 32.4 ms). Q3 loses most against its local figure; its counters equal the
  local ones.
- **The miss is small but consistent.** Q3 is above 3 × in every run (3.01–3.04 ×). DuckDB's
  1 ms print resolution puts its 33 ms anywhere in 32.5–33.5 ms, so 2.98–3.07 × for Q3 in the
  median run. Phase 18 measured Q3 at 60 ×; pre measured 48 ×.
- Q1 at 5.88 × is above the cost model's 4.9 × with the lever (reported only).
- **Results equal DuckDB's** in every pre and post run (`crosscheck.txt`): 803158012856,
  46731430514017 and 894962292227.
- **Deterministic, every post run (`-1`, `-2`, `-3`, `-5`), per query:**

  | Line | Q1 | Q2 | Q3 | Gate | Met |
  | --- | --- | --- | --- | --- | --- |
  | `rows_merged`, `rows_local` | 0, 0 | 0, 0 | 0, 0 | 0 | yes |
  | `groups_bulk + groups_skipped` / `groups_total` | 258 / 258 | 258 / 258 | 258 / 258 | equal | yes |
  | values decoded per row | 1.0000 | 2.0000 | 1.0384 | 1.00; 2.00; ≤ 1 + 2f + 0.01 = 1.0484 (`f` = 0.0192) | yes |
  | (`values_checked_fused` + `_cached`) per row | 1.00 | 2.00 | 1.00 (10 000 000; 516 abandoned) | 1.00; 2.00; rows to 1.01 × rows | yes |
  | `values_boxed` | 0 | 0 | 0 | reported | |
  | `chunks_checked_structural`, `crc_bytes` | 258, 22.5 MB | 516, 33.8 MB | 774, 45.0 MB | reported | |

  Pre had no format-2 groups: `rows_merged` 10 000 000 per query, every group counter 0, and
  Q3 decoded 2.93 values a row.
- **Layout.** Group-size histogram: 257 groups of 2^15..2^16 entries and one of 2^13..2^14
  (258 deep groups, ≈ 38 760 lines each; the spec expected about 260). Pre: 50 763 Phase 15
  blocks of 2^7..2^8.
- **Load, compaction, size, memory** (post medians, pre in brackets): load 734.6 s (736.3 s),
  `lsm_compact_all` 9.37 s (11.35 s), 14.75 bytes a row on disk for the row tree (15.74) and 57.52
  for every tree (58.52), peak RSS 2 236 MiB (2 373 MiB). The 10 M runs use the loader from
  before row 33(d)'s fixes.

### The e-shop (exit 4)

#### Paced, 180 ops/s, analytics at 5/s (service time from execution start)

Every run measured the same work: 2 127 checkout, 5 417 cart, 1 055 price_stock, 7 661–7 662
facet, 1 069 facet_global, 4 271 history and 600 analytics samples, with 0 analytics skipped.

| p50 | Pre | Post | × | `p25-post-5` | 24b post | Gate | Met |
| --- | --- | --- | --- | --- | --- | --- | --- |
| analytics | 120.9 ms | 14.0 ms | 0.116 | 14.3 ms | 117.2 ms | ≤ 0.3 × (cost model 0.08–0.17 ×) | yes |
| checkout | 643.6 µs | 559.5 µs | 0.869 | 646.3 µs | 637.9 µs | ≤ 1.1 × | yes |
| cart | 476.4 µs | 411.7 µs | 0.864 | 483.4 µs | 471.8 µs | ≤ 1.1 × | yes |
| price_stock | 491.9 µs | 427.5 µs | 0.869 | 502.1 µs | 487.2 µs | ≤ 1.1 × | yes |
| facet | 941.2 µs | 887.2 µs | 0.943 | 905.6 µs | 943.7 µs | ≤ 1.1 × | yes |
| facet_global | 39.1 µs | 34.9 µs | 0.893 | 40.2 µs | 39.1 µs | ≤ 1.1 × | yes |
| history | 220.8 µs | 201.4 µs | 0.912 | 216.2 µs | 220.3 µs | ≤ 1.1 × | yes |
| facet p99 | 6.19 ms | 5.75 ms | 0.928 | 5.88 ms | 5.95 ms | ≤ 1.25 × | yes |

- The analytics thread's `(rows_bulk + rows_skipped) / rows_examined` is **0.9944** in every
  post run (pre 0.0000; cost model ≈ 0.99), from the analytics queries' own captures: per query
  150 groups, all bulk, and 3 368 of 603 368 sequences merged (the memtable's newest).
  `values_boxed` is 0.
- The single runs spread: post checkout 630.8, 559.5 and 549.8 µs; facet_global 38.3, 34.9 and
  30.9 µs post against 42.1, 39.1 and 38.3 µs pre.
- `order_lines` group-size histogram at the end of the paced run: 8 groups of 2^11..2^12 and 142
  of 2^12..2^13 entries (flush-sized groups; the run never compacts them deep). Pre: 3 045 Phase 15
  blocks of 2^7..2^8.
- Per-operation counts are as in 24b: facet roots captured/op 1.000, index apply/commit 0.36,
  facet rows fetched/op 3.5, 0 `NotCovered` fallbacks in every run.

#### Closed loop, 120 s (analytics unpaced)

| | Pre | Post | × | `p25-post-5` | Gate | Met |
| --- | --- | --- | --- | --- | --- | --- |
| ops/s | 3 507 | 3 675 | 1.048 | 3 608 | ≥ 0.95 × | yes |
| facet p99 | 15.34 ms | 14.75, 14.79, 14.87 ms | | 14.86 ms | ≤ 338 ms, every run | yes |
| commits/s | 1 285 | 1 342 | | 1 318 | reported | |
| analytics queries in 120 s, p50 | 481, 244.1 ms | 2 115, 49.7 ms | | 2 140, 50.1 ms | reported | |
| analytics bulk ratio | 0.0000 | 0.930 | | 0.931 | reported | |
| p50 checkout, cart, price_stock | 1.37, 2.52, 2.34 ms | 1.18, 2.42, 2.24 ms | | 1.26, 2.49, 2.32 ms | reported | |
| p50 facet, facet_global, history | 1.33 ms, 18.7 µs, 230.8 µs | 1.29 ms, 17.7 µs, 206.6 µs | | 1.31 ms, 18.1 µs, 212.7 µs | reported | |

### `facet-sel` (exit 5) and D4's precondition

`facet-sel --rows 1000000 --iterations 5`, p50s. The three tables are compacted after the load
in pre and post (`sel_col` has 69 groups of 2^13..2^14 entries post; `sel_row` is left as
Phase 24b measured it).

#### Column-primary table (`sel_col`)

| Point | Pre bitmap lookup | Post (`-1..3`) | `p25-post-5` | × pre (`-5`) | Pre table-columns lookup | Post | × | Pre `Bitmap` counts | Post | × |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 0.1 % | 1.118 ms | 403.9 µs | 167.5 µs | 0.150 | 64.6 ms | 7.91 ms | 0.122 | 1.497 ms | 1.489 ms | 0.995 |
| 1 % | 331.3 ms | 4.72 ms | 724.7 µs | 0.002 | 135.5 ms | 8.73 ms | 0.064 | 3.446 ms | 3.396 ms | 0.985 |
| 3 % | 416.8 ms | 10.22 ms | 1.719 ms | 0.004 | 154.2 ms | 9.97 ms | 0.065 | 8.182 ms | 8.059 ms | 0.985 |
| 7 % | 465.5 ms | 20.80 ms | 3.945 ms | 0.008 | 158.4 ms | 12.70 ms | 0.080 | 830.2 µs | 800.4 µs | 0.964 |
| 15 % | 570.1 ms | 47.26 ms | 8.510 ms | 0.015 | 166.2 ms | 20.92 ms | 0.126 | 867.8 µs | 844.7 µs | 0.973 |
| 25 % | 714.8 ms | 77.96 ms | 13.56 ms | 0.019 | 175.7 ms | 25.47 ms | 0.145 | 624.9 µs | 610.8 µs | 0.978 |
| 50 % | 1 015 ms | 153.2 ms | 27.50 ms | 0.027 | 194.7 ms | 38.40 ms | 0.197 | 636.8 µs | 613.7 µs | 0.964 |

- Gates: bitmap lookup ≤ 0.5 × pre at 0.1 % and ≤ 0.25 × at 1–50 %, met on `p25-post-5` and
  already on `p25-post-1..3` (0.361 × and 0.014–0.151 ×). Table-columns lookup ≤ 0.5 ×, met
  (0.063–0.203 × on `p25-post-5`). `Bitmap` counts ≤ 1.15 ×, met (0.971–1.001 × on
  `p25-post-5`).
- The column `Fetch` counts (`counts+residual`) after A10c: 241 µs, 1.16 ms and 3.04 ms at
  0.1, 1 and 3 % (`p25-post-1..3`: 490 µs, 4.99 ms, 15.5 ms; pre 1.18, 327.6, 416.8 ms).
- **Reported:** the column table's table-columns lookup against `sel_proj`'s projection scan,
  `p25-post-5` (post-1..3 medians alike): 1.21 ×, 0.84 ×, 0.86 ×, 0.85 ×, 0.98 ×, 0.86 × and
  0.86 × from 0.1 % to 50 %.

#### D4's precondition (column forced bitmap lookup ≤ 3 × the projection's)

| Point | `p25-post-1`, `-2`, `-3` (`bb6f342`) | Medians | `p25-post-5` column | Projection | Ratio | Cost model | Met |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 0.1 % | 3.98, 3.90, 4.13 × | 4.04 × | 167.5 µs | 101.1 µs | **1.66 ×** | 0.9–1.3 × | yes |
| 1 % | 5.54, 4.30, 7.07 × | 5.73 × | 724.7 µs | 847.0 µs | **0.86 ×** | 0.55–0.75 × | yes |
| 3 % | 4.89, 4.94, 6.62 × | 5.62 × | 1.719 ms | 1.859 ms | **0.92 ×** | 0.6–0.75 × | yes |
| 7–50 % (reported) | 4.8–5.9 × | 5.2–5.8 × | | | 0.94–1.02 × | | |

- On `bb6f342` the precondition missed at every point (row 33(a) cites post-1 and -2; post-3
  agrees). The user chose "A10c, then measure again" (row 33). On `eac3fe1` it is met at all
  three points, in the single run that row 33(c) named for it. The 0.1 % point is above the cost
  model (1.66 × against 0.9–1.3 ×); 1 % and 3 % are slightly above theirs. The projection's
  figures equal `p25-post-1..3`'s (99.9 µs, 822.9 µs and 1.82 ms medians).
- **Outcome:** D4's precondition is met. Phase 25b may start with item B1.

#### Automatic choice (≤ 1.25 × the fastest forced path, every point, every post run)

- **Column table, `p25-post-5`:** met everywhere except the lookup at 50 %: the planner takes the
  table-columns scan (39.5 ms) where the bitmap lookup takes 27.5 ms, **1.436 ×**. This is the
  consequence of one constant (`BITMAP_MAX_FRACTION_COLUMN` = 0.35) that row 33(c) accepted
  before the run (locally 1.3–1.6 ×). The `Fetch` counts at 25 % are 1.113 × (within the gate).
  On `p25-post-1..3` (fraction 0.02) every column point was within 1.093 ×.
- **Row table, `p25-post-2`:** counts+residual at 1 %, **1.327 ×**. The automatic plan is the
  same `Fetch` path as the forced one. The forced run took 12.4 ms and the automatic one
  16.5 ms (minimum 12.0 ms); the forced fetch spreads 12.4–19.6 ms across the post runs at this
  point. In `p25-post-1`, `-3` and `-5` the point is 1.010, 1.001 and 0.989 ×. This is the
  timing spread of one path, not a planner choice. The row tables' code is unchanged by A10c.
- Every other point on the row, row-with-projection and column tables, in every post run, is
  within 0.958–1.113 ×.

#### Row table (`sel_row`): forced paths ≤ 1.15 × pre

Medians of `p25-post-1..3` against `p25-pre-1..3`, every point 0.1–50 %:

| Sweep | Bitmap / fetch path | Scan path |
| --- | --- | --- |
| lookup | 0.892–1.034 × | 1.024–1.058 × |
| counts | 0.958–0.995 × | 0.985–1.058 × |
| counts+residual | 0.869–1.052 × | 0.986–1.038 × |

All are within 1.15 ×. `p25-post-5` is within 0.963–1.132 × (the largest is the 1 % lookup,
17.93 ms in that single run).

### Carry-overs (exit 6)

- **Row 27(a), `facet_plan` and the facet_global p50.** A2's trim rule did not fire (note 3).
  The paced facet_global p50 is 34.9 µs, 0.893 × pre, and **≤ 37.8 µs** (1.1 × `p24b-pre`'s
  34.4 µs) on the same kernel, so row 27(a) is closed by the spec's rule (decision log row 34).
  No code targeted it: this phase's pre, which is Phase 24b's engine, is itself at 39.1 µs
  (38.3–42.1 µs). Row 27(a)'s gap therefore reads as run-to-run spread. `p25-post-5` alone is
  40.2 µs.
- **Row 27(b), the 1 % row lookup.** The `p25-pre` runs measured 19.01, 15.85 and 11.42 ms.
  Their median, **15.85 ms**, is ≤ 16.74 ms (1.15 × `p24b-pre`'s 14.56 ms), so row 27(b) is
  closed as run-to-run spread and A2's 1 % profile does not run. The post side is 15.03 ms,
  0.949 × pre (single runs 18.92, 13.59, 15.03 ms; `p25-post-5` 17.93 ms).
- **Orphans after a quiet reopen** (row 22): met by item A1's tests (note 2).
- **The row build** (rows 14(a), 16, 18): re-deferred to P3 (decision 6). The new ids-only kind,
  LSM warm key range of 100: 81.4 µs ids only against 113.8 µs with rows post (pre 102.3 against
  114.9 µs). The row image is about 28 % of the operation post.

### No regression (exit 8)

`lsm-reads --rows 1000000 --ops 20000`, p50, medians of three:

| Kind | Pre | Post | × | `p25-post-5` | 24b post | Gate | Met |
| --- | --- | --- | --- | --- | --- | --- | --- |
| LSM point by key, cold | 12.04 µs | 11.37 µs | 0.944 | 11.28 µs | 10.99 µs | ≤ 1.05 × | yes |
| LSM point by key, warm | 4.61 µs | 4.23 µs | 0.917 | 4.42 µs | 3.78 µs | ≤ 1.05 × | yes |
| LSM key range of 100, blocks per op | 4.267 | 4.267 | | 4.267 | 4.267 | ≤ pre + 0.5 | yes |
| index point `(category, id)`, warm | 8.61 µs | 7.75 µs | 0.900 | 7.82 µs | 7.33 µs | ≤ 1.1 × | yes |
| index 100 rows of a category, warm | 108.4 µs | 97.8 µs | 0.902 | 100.5 µs | 92.4 µs | ≤ 1.1 × | yes |
| index 100 entries of a category, warm | 41.27 µs | 41.95 µs | 1.016 | 42.59 µs | 40.92 µs | ≤ 1.1 × | yes |
| index first entry of a category, warm | 3.32 µs | 3.46 µs | 1.041 | 3.54 µs | 3.21 µs | ≤ 1.1 × | yes |
| query point by key, warm | 7.76 µs | 7.06 µs | 0.910 | 7.01 µs | 6.53 µs | ≤ 1.1 × | yes |
| query first entry of a category, warm | 6.32 µs | 6.40 µs | 1.012 | 6.43 µs | 6.25 µs | ≤ 1.1 × | yes |
| query point by key, bitmap copy, warm | 7.75 µs | 7.10 µs | 0.916 | 7.16 µs | 6.61 µs | ≤ 1.1 × | yes |
| plan only, warm | 1.43 µs | 1.43 µs | 1.004 | 1.44 µs | 1.44 µs | ≤ 1.1 × | yes |
| column-primary point by key, warm | 23.67 µs | 6.35 µs | 0.268 | 5.36 µs | | ≤ 1.1 × | yes |
| column-primary point by key, cold | 149.5 µs | 7.17 µs | 0.048 | 6.13 µs | | reported | |
| `latency --representations index` commit p50 | 32.07 µs | 29.42 µs | 0.917 | 38.06 µs | | ≤ 1.1 × | yes |
| `explain` of Q1–Q3 | | unchanged | | | | golden | yes |

- The commit p50's single runs are 29.20, 33.73 and 32.07 µs pre, and 38.20, 29.42 and 27.45 µs
  post.
- **Reported, not gated:** the column-primary `RowId range of 10 000` is 1.70 × pre warm
  (6.04 → 10.24 ms) and 1.77 × cold, and its blocks per op rose from 43.6 to 67.8. Its key
  range of 100, ids only, is 0.19 × (290 → 54 µs). Column point reads read 6.9 blocks per op
  (5.0 in `p25-post-5`) against 2.0 (one chunk per needed column, a known limit).
- `wa-lsm-100` (exit 13, reported in both phases): write amplification 2.44 and 113.8 pre
  against 2.44 and 120.8 post (with debt 140.2 against 147.2); `p25-post-5` 131.2.

### Local exits (1, 2 and 7)

- **Exit 1 (format 2, encodings)** and **exit 2 (the scan merges only overlaps):** met by the
  items' tests, goldens, the property tests against `merge_all`, the corruption tests per rule
  and mode, and the counter tests (notes 4–10, 13–14). These are **cut, not missed** (decision
  14, row 30): RLE (A8) with its goldens and tests, moved to P3;
  `dict_select_evaluates_each_entry_once` (A7's per-entry DICT `select`); and A9's typed
  MIN/MAX with the Fx-map fallback.
- **Exit 7 (correctness):** the full DoD with loom, `RIZZDB_LSM_TINY` and the
  `RIZZDB_STORAGE=column` run passed at every item. The last run was at `944890d` (1 281 passed,
  1 skipped). The crash campaigns (`release-checked`) were 1 200 runs after A6b (`65e85d5`), and
  300 runs at A10 (`6f1828a`), A10b (`3b86118`) and A10c (`95efd95`), plus 100 after A10b's
  review fix. None failed.

### DuckDB at 50 M lines (exit 9)

Reported only; Phase 27 gates it with three runs (decision 7).

- **`p25-analytics-50m-1`** (`bb6f342`): the load failed after 50 min at ≈ 41 M lines. The error
  was `WriteStalled` ("the maximum of frozen memtables"), with peak RSS 8.8 GB. The cause was
  EMFILE under the VM's soft open-files limit of 1 024 (row 33(d)). No query ran.
- **`p25-analytics-50m-2`** (`1840cde`, `ulimit_n` 1 048 576 in `host.txt`): ok.

| Query | RizzDB warm / cold | DuckDB 1 thread warm / cold | DuckDB 4 threads warm / cold | Warm ÷ DuckDB 1 / 4 threads | Cold ÷ DuckDB 1 / 4 threads |
| --- | --- | --- | --- | --- | --- |
| Q1 | 299.6 / 666.3 ms | 49 / 426 ms | 25 / 303 ms | 6.11 / 11.98 × | 1.56 / 2.20 × |
| Q2 | 499.4 / 837.6 ms | 176 / 260 ms | 82 / 107 ms | 2.84 / 6.09 × | 3.22 / 7.83 × |
| Q3 | 505.7 / 969.3 ms | 158 / 235 ms | 74 / 90 ms | 3.20 / 6.83 × | 4.12 / 10.77 × |

- Results equal DuckDB's: 4015940404699, 233710037382717 and 4482210323300.
- Counters as at 10 M: 1 288 groups, all bulk, `rows_merged = rows_local = 0`, 1.0000, 2.0000
  and 1.0383 values decoded a row. Histogram: 1 286 groups of 2^15..2^16 entries and 2 of
  2^13..2^14.
- Load 275.9 s and `lsm_compact_all` 49.1 s (wall 5:37 for the whole command). Peak RSS 317 MiB
  (325 432 KiB in `eshop-analytics.time`). 14.75 bytes a row for the row tree (737 MB) and 57.53
  for every tree (2.88 GB). The load is faster and smaller than the 10 M runs' (735 s, 2.2 GiB)
  because of row 33(d)'s loader fixes (an executor, periodic `gc()`, and the own-write key set
  instead of an O(n²) scan), which the 10 M runs at `bb6f342` and `eac3fe1` predate. The query
  path is the same.
- Q2 and Q3 stay at about the 10 M ratios (2.84 × and 3.20 × against 2.73 × and 3.02 ×).

## Part B (Phase 25b)

Item B6's results (`p25b-post-1..3` at `3ae6c65` against `p25-post-1..3`, decision 15) are in
[phase-25b-results.md](phase-25b-results.md). Every no-regression gate of exit 13 is met. Q3
stays above criterion 4's 3 × DuckDB (3.14 ×; RizzDB's own Q3 1.014 ×), as in Part A.
