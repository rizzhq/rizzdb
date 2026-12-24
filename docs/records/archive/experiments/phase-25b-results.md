# Phase 25b results — projections retired

Exit 13 of the [Phase 25 spec](../phases/phase-25-column-format-v2-and-projections-retired.md#part-b-phase-25b-projections-retired):
no regression, and the effect of retirement. Part A's results are in
[phase-25-results.md](phase-25-results.md).

- **Commits measured:**
  - pre (decision 15: Phase 25b's pre is Phase 25a's post): `bb6f342a4be7ba38423e76432e879c67372737fd`,
    runs `p25-post-1..3`. These are before A10c;
  - pre after A10c: `eac3fe177288e986fc6a4801a21c96edb95d3ec3`, run `p25-post-5`. It is a single
    run, used where A10c changed the measured path (below);
  - post: `3ae6c65d96b11cb40473c6dbab3c745bc388496c`, runs `p25b-post-1..3`. That commit is item
    B5's code (`cab8eaa`) plus two docs commits.
- **Host:** GCE `c3-standard-4-lssd` Spot, us-central1-a, through the bench gateway, suite
  `columns`. Every run's status is `ok`. Raw outputs: [`raw/`](../../experiments/raw/).
- **Kernel:** `6.1.0-56-cloud-amd64` in every pre and post run. By the spec's rule ("Measurement";
  decision 15), no control run was needed, and none was made.
- **Which pre a figure is read against.** A10c changed only the column-primary fetch path
  (`LsmAuthority::multi_get` with `Projection::Columns`) and `BITMAP_MAX_FRACTION_COLUMN`. So
  `sel_col`'s bitmap lookup, its `Fetch` counts and its automatic choice are read against
  `p25-post-5`. Against `p25-post-1..3` they would show A10c's 0.16–0.48 ×, not Phase 25b's
  effect. The column-primary point read by key is shown against both. Every other figure is the
  median of `p25b-post-1..3` against the median of `p25-post-1..3`, with `p25-post-5` as a check.
- **Accepted differences** (decision 15): (a) `wa-lsm-100` loses `items_p`, and with it the
  reader that scanned it (row 35(a)); (b) `facet-sel`'s `sel_proj` stays as a row table with no
  projection, and its `row+projection` sweep is dropped; (c) the binary's formats (generation B).
- **Spend:** three gateway launches, about 26 min each. That is ≈ $0.18 at row 25's ≈ $0.06 a
  run, not yet checked against billing.

## Headline

| Exit 13 gate | Pre | Post | × | Met |
| --- | --- | --- | --- | --- |
| e-shop paced p50s ≤ 1.1 × (7 operations) | | | 0.844–0.993 | yes |
| e-shop closed-loop ops/s ≥ 0.95 × | 3 675 | 3 668 | 0.998 | yes |
| `lsm-reads` LSM point by key cold / warm ≤ 1.05 × | 11.37 / 4.23 µs | 11.15 / 4.02 µs | 0.981 / 0.949 | yes |
| `lsm-reads` key range of 100, blocks per op ≤ pre + 0.5 | 4.267 | 4.265 | | yes |
| `lsm-reads` index, query and plan kinds, warm ≤ 1.1 × | | | 0.941–1.002 | yes |
| `lsm-reads` column-primary point by key warm ≤ 1.1 × | 6.35 µs (`-5`: 5.36 µs) | 5.36 µs | 0.844 (`-5`: 1.000) | yes |
| `latency --representations index` commit p50 ≤ 1.1 × | 29.41 µs | 28.43 µs | 0.967 | yes |
| `facet-sel` `sel_row` forced paths ≤ 1.15 ×, every point | | | 0.819–1.041 | yes |
| `facet-sel` `sel_col` forced paths ≤ 1.15 ×, every point | | | 0.901–1.031 (lookup and `Fetch` against `-5`) | yes |
| analytics Q2 / Q3 warm ≤ 1.1 × | 98.38 / 99.73 ms | 99.86 / 101.08 ms | 1.015 / 1.014 | yes |
| criterion 4 still met: Q2 / Q3 ≤ 3 × DuckDB 1 thread | 2.73 / 3.02 × | **2.77 / 3.14 ×** | | Q2 yes; **Q3 no** (as in 25a) |
| *Reported:* `wa-lsm-100` write amplification (window / with debt) | 120.8 / 147.2 | 124.9 / 148.4 | 1.034 / 1.009 | reported |
| *Reported:* peak RSS of every command | | | see [Peak RSS](#peak-rss-reported) | reported |
| *Reported:* deleted lines (`c523f29~1..cab8eaa`, `crates/`) | | 3 325 inserted, 13 762 deleted | | reported |

Every gate on no regression is met. **One clause is missed:** "criterion 4 still met". Q3 is at
3.14 × DuckDB's one-thread warm time, against 3.02 × in `p25-post`. Q3 already missed criterion 4
in Phase 25a, and decision log row 34(a) left that miss open for Phase 27. RizzDB's own Q3 moved
1.014 ×. The rest of the ratio's rise is DuckDB printing 32 ms instead of 33 ms in two of the
three runs (see [Analytics](#analytics-at-10-m-lines)). The miss is recorded, and decision log
row 40 asks the coordinator to confirm it.

## The e-shop

### Paced, 180 ops/s, analytics at 5/s (service time from execution start)

Every run measured the same work as Phase 25a's: 2 127 checkout, 5 417 cart, 1 055 price_stock,
7 661–7 662 facet, 1 069 facet_global, 4 271 history and 600 analytics samples, with 0
analytics skipped.

| p50 | Pre | Post | × | `p25-post-5` | Post single runs | Gate | Met |
| --- | --- | --- | --- | --- | --- | --- | --- |
| checkout | 559.5 µs | 554.2 µs | 0.990 | 646.3 µs | 522.8, 554.2, 590.6 | ≤ 1.1 × | yes |
| cart | 411.7 µs | 400.6 µs | 0.973 | 483.4 µs | 398.7, 400.6, 433.6 | ≤ 1.1 × | yes |
| price_stock | 427.5 µs | 420.5 µs | 0.984 | 502.1 µs | 408.9, 420.5, 451.3 | ≤ 1.1 × | yes |
| facet | 887.2 µs | 845.9 µs | 0.953 | 905.6 µs | 797.6, 845.9, 878.3 | ≤ 1.1 × | yes |
| facet_global | 34.9 µs | 29.5 µs | 0.844 | 40.2 µs | 23.6, 29.5, 34.6 | ≤ 1.1 × | yes |
| history | 201.4 µs | 185.8 µs | 0.922 | 216.2 µs | 159.2, 185.8, 199.9 | ≤ 1.1 × | yes |
| analytics | 14.02 ms | 13.92 ms | 0.993 | 14.26 ms | 13.87, 13.92, 14.03 | ≤ 1.1 × | yes |
| facet p99 | 5.75 ms | 5.83 ms | 1.015 | 5.88 ms | 5.83, 5.81, 5.86 | reported | |

- From the scheduled start, the p50s are 0.904–0.993 × (facet_global 109.1 → 98.6 µs).
- Deterministic, every post run: the analytics `(rows_bulk + rows_skipped) / rows_examined` is
  0.9944; facet roots captured/op is 1.000; 0 `NotCovered` fallbacks; index apply/commit is
  0.36; facet rows fetched/op is 3.5. The `order_lines` histogram is 8 groups of 2^11..2^12 and
  142 of 2^12..2^13, as in pre. `representations` reports 9 324 884 index bytes, as in pre
  (pre also printed `segments: 0, deltas: 0`).

### Closed loop, 120 s (analytics unpaced)

| | Pre | Post | × | `p25-post-5` | Post single runs | Gate | Met |
| --- | --- | --- | --- | --- | --- | --- | --- |
| ops/s | 3 675 | 3 668 | 0.998 | 3 608 | 3 653, 3 668, 3 677 | ≥ 0.95 × | yes |
| commits/s | 1 342 | 1 339 | 0.998 | 1 318 | | reported | |
| facet p99 | 14.79 ms | 14.72 ms | 0.995 | 14.86 ms | 14.72, 14.70, 14.72 | reported | |
| analytics queries in 120 s, p50 | 2 115, 49.7 ms | 2 016, 52.2 ms | 0.953, 1.051 | 2 140, 50.1 ms | | reported | |
| p50 checkout, cart, facet, history | 1.18, 2.42, 1.29 ms, 206.6 µs | 1.22, 2.43, 1.31 ms, 211.0 µs | 1.005–1.032 | | | reported | |
| analytics bulk ratio | 0.930 | 0.931 | | 0.931 | | reported | |

## `lsm-reads` (exit 8's kinds)

`lsm-reads --rows 1000000 --ops 20000`, p50, medians of three:

| Kind | Pre | Post | × | `p25-post-5` | Gate | Met |
| --- | --- | --- | --- | --- | --- | --- |
| LSM point by key, cold | 11.37 µs | 11.15 µs | 0.981 | 11.28 µs | ≤ 1.05 × | yes |
| LSM point by key, warm | 4.23 µs | 4.02 µs | 0.949 | 4.42 µs | ≤ 1.05 × | yes |
| LSM key range of 100, blocks per op | 4.267 | 4.265 | | 4.267 | ≤ pre + 0.5 | yes |
| index point `(category, id)`, warm | 7.75 µs | 7.65 µs | 0.988 | 7.82 µs | ≤ 1.1 × | yes |
| index 100 rows of a category, warm | 97.8 µs | 95.9 µs | 0.981 | 100.5 µs | ≤ 1.1 × | yes |
| index 100 entries of a category, warm | 41.95 µs | 41.90 µs | 0.999 | 42.59 µs | ≤ 1.1 × | yes |
| index first entry of a category, warm | 3.46 µs | 3.46 µs | 1.002 | 3.54 µs | ≤ 1.1 × | yes |
| query point by key, warm | 7.06 µs | 6.72 µs | 0.952 | 7.01 µs | ≤ 1.1 × | yes |
| query first entry of a category, warm | 6.40 µs | 6.34 µs | 0.991 | 6.43 µs | ≤ 1.1 × | yes |
| query point by key, bitmap copy, warm | 7.10 µs | 6.68 µs | 0.941 | 7.16 µs | ≤ 1.1 × | yes |
| plan only, warm | 1.43 µs | 1.37 µs | 0.958 | 1.44 µs | ≤ 1.1 × | yes |
| column-primary point by key, warm | 6.35 µs | 5.36 µs | 0.844 (1.000 × `-5`) | 5.36 µs | ≤ 1.1 × | yes |
| column-primary point by key, cold | 7.17 µs | 6.33 µs | 0.883 | 6.13 µs | reported | |
| `latency --representations index` commit p50 | 29.41 µs | 28.43 µs | 0.967 | 38.06 µs | ≤ 1.1 × | yes |

- The commit p50's single runs are 38.20, 29.41 and 27.45 µs pre, and 29.47, 28.13 and 28.43 µs
  post.
- The column-primary point read by key equals `p25-post-5`'s (5.36 µs), so its gain against
  `p25-post-1..3` belongs to A10c, not to Phase 25b.
- **Reported:** column-primary `RowId range of 10 000` warm 10.24 → 10.71 ms (1.046 ×;
  `p25-post-5` 10.61 ms); key range of 100, ids only, LSM 81.4 → 79.8 µs, column-primary 54.4 →
  49.1 µs.

## `facet-sel` (row and column-primary tables)

`facet-sel --rows 1000000 --iterations 5`, p50s, medians of three. `sel_proj` is loaded,
indexed and compacted as before, but has no projection, and its sweep is not run (decision 15(b);
the shared cache sees the same three tables). The load takes 20.7 s instead of 28.5–29.9 s, and
the command's wall time is 203 s instead of 323 s, because the projection is neither built nor
swept.

| Table, sweep | Bitmap / fetch path | Scan path | Pre read against | Gate | Met |
| --- | --- | --- | --- | --- | --- |
| `sel_row` lookup | 0.965–1.019 × | 0.976–1.036 × | `p25-post-1..3` | ≤ 1.15 × | yes |
| `sel_row` counts | 0.998–1.041 × | 0.965–1.029 × | `p25-post-1..3` | ≤ 1.15 × | yes |
| `sel_row` counts+residual | 0.819–1.019 × | 0.993–1.031 × | `p25-post-1..3` | ≤ 1.15 × | yes |
| `sel_col` lookup | 0.901–1.021 × | 0.942–1.024 × | bitmap `p25-post-5`, scan `p25-post-1..3` | ≤ 1.15 × | yes |
| `sel_col` counts | 0.984–1.030 × | 0.971–1.009 × | `p25-post-1..3` | ≤ 1.15 × | yes |
| `sel_col` counts+residual | 0.921–1.024 × | 0.998–1.029 × | fetch `p25-post-5`, scan `p25-post-1..3` | ≤ 1.15 × | yes |

- Each range covers the seven points, 0.1 % to 50 %. The largest is `sel_row`'s `Bitmap` counts
  at 1 %, 3.38 → 3.52 ms (1.041 ×).
- Against `p25-post-5` the `sel_row` forced paths are within 0.811–1.062 ×. The 1 % row lookup is
  14.55 ms post (single runs 11.70, 14.55 and 15.17 ms), against 15.03 ms pre and 17.93 ms in `p25-post-5`.
- **A10c, not 25b:** against `p25-post-1..3`, `sel_col`'s bitmap lookup is 0.157–0.401 × and its
  `Fetch` counts are 0.190–0.476 ×. Against `p25-post-5` they are 0.901–1.024 ×.
- **Automatic choice** (exit 5's ≤ 1.25 × the fastest forced path; reported here): every point on
  both tables, in every post run, is within 0.956–1.085 ×, except `sel_col`'s lookup at 50 %. There
  the planner takes the table-columns scan (39.4 ms) where the bitmap lookup takes 25.3 ms:
  1.518–1.558 × in the three runs, and 1.546 × in `p25b-post-1`. This is Phase 25a's recorded miss
  (1.436 × in `p25-post-5`, rows 33(c) and 34(b)). The single 0.35 constant is unchanged. The
  automatic path's own time is 39.35 ms against 39.50 ms in `p25-post-5`. The ratio grew because
  the forced bitmap lookup got faster (27.50 → 25.31 ms, 0.920 ×). Row 34(b)'s other point, the
  row counts+residual at 1 %, is within 0.989–1.006 × in every post run.

## Analytics at 10 M lines

`eshop-analytics --lines 10000000` with the DuckDB side in the same run (DuckDB v1.1.3). RizzDB
warm is the median of 5 warm runs; DuckDB warm is the median of its three rounds, in whole
milliseconds.

| Query | Pre warm / cold | Post warm / cold | Warm × | DuckDB 1 thread warm, post runs | Post ÷ DuckDB 1 thread, per run | Median | Gate |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Q1 | 58.8 / 140.5 ms | 59.2 / 148.3 ms | 1.008 | 10, 10, 10 ms | 5.92, 5.92, 5.93 | 5.92 × | reported |
| Q2 | 98.4 / 162.6 ms | 99.9 / 170.2 ms | **1.015** | 36, 36, 36 ms | 2.76, 2.77, 2.78 | **2.77 ×** | ≤ 1.1 ×: met; ≤ 3 ×: met |
| Q3 | 99.7 / 173.4 ms | 101.1 / 181.0 ms | **1.014** | 32, 32, 33 ms | 3.16, 3.14, 3.06 | **3.14 ×** | ≤ 1.1 ×: met; ≤ 3 ×: **missed** |

- **Q3 against DuckDB.** RizzDB's Q3 is 100.6–101.1 ms in the post runs and 99.4–100.3 ms in
  pre. DuckDB's Q3 printed 33 ms in every pre run and in `p25-post-5`, but 32, 32 and 33 ms in
  the post runs. At DuckDB's 1 ms resolution, 101.1 ms is 3.02–3.11 × anything printed as 33 ms,
  and 3.11–3.21 × anything printed as 32 ms. So of the ratio's rise from 3.02 × to 3.14 ×, about
  0.04 is RizzDB (1.014 ×) and the rest is the rounding of DuckDB's timer. Either way, Q3 is above
  3 × in every post run, as it was in every Phase 25a run. Phase 25b does not touch the scan or
  the executor.
- Results equal DuckDB's in every post run: 803158012856, 46731430514017 and 894962292227.
- Deterministic, every post run, the same as Phase 25a: `rows_merged = rows_local = 0`; 258 of 258
  groups bulk; 1.0000, 2.0000 and 1.0384 values decoded a row; `values_boxed` 0. The group-size
  histogram is 257 groups of 2^15..2^16 and one of 2^13..2^14. The run bytes are equal to the byte
  (147.5 MB row tree, 575.2 MB every tree).
- Cold is 1.044–1.055 × (reported; the single runs spread 134.8–184.1 ms pre).
- **Not 25b:** load 50.3–51.0 s against 735 s, peak RSS 121–128 MiB against 2 236 MiB, and
  `analytics-du` 575 MB against 722 MB. These come from row 33(d)'s loader fixes (an executor,
  periodic `gc()`, the own-write key set), which `p25-post-1..3` and `p25-post-5` predate. The query
  path is the same.

## Write amplification at 100 commits/s (`wa-lsm-100`, reported)

`latency --seconds 600 --storage lsm --commit-rate 100`. In pre, the workload has `items_p`, the
index and a reader that scans `items_p` (`column aggregate scan`). In post it has the index only.

| | Pre (`p25-post-1..3`) | Post (`p25b-post-1..3`) | × | `p25-post-5` |
| --- | --- | --- | --- | --- |
| WAL only | 2.440 | 2.440 | 1.000 | 2.439 |
| WAL + checkpoints + manifests (window) | 120.8 (110.2, 120.8, 120.8) | 124.9 (135.2, 121.4, 124.9) | 1.034 | 131.2 |
| with debt | 147.2 (136.6, 147.2, 147.2) | 148.4 (158.7, 144.9, 148.4) | 1.009 | 157.6 |
| commits/s | 99.7 | 99.7 | | 99.7 |

**Is `p25b-post-1`'s 158.7 a regression?** No. It reflects how many compactions happen to land
inside the 600-s window, plus decision 15(a)'s intended removal of the segment files. Comparing
`p25b-post-1` (158.7) with `p25-post-1` (136.6) sets the run with the most window compactions
against the run with the fewest. The run-by-run bytes:

| Run | Commit | Push-downs | Bytes from level-0 inputs | L1 merges (bytes) | Trivial moves | Segment bytes, window / debt | Window WA | With debt |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `p25-post-1` | `bb6f342` | 4 | 249.2 MB | 0 | 4 | 6.78 / 7.04 MB | 110.2 | 136.6 |
| `p25-post-2` | `bb6f342` | 5 | 275.1 MB | 0 | 4 | 6.78 / 7.04 MB | 120.8 | 147.2 |
| `p25-post-3` | `bb6f342` | 5 | 275.2 MB | 0 | 4 | 6.78 / 7.04 MB | 120.8 | 147.2 |
| `p25-post-5` | `eac3fe1` | 6 | 301.1 MB | 0 | 4 | 6.78 / 7.04 MB | 131.2 | 157.6 |
| `p25b-post-1` | `3ae6c65` | 6 | 301.2 MB | 2 (17.2 MB) | 2 | — | 135.2 | 158.7 |
| `p25b-post-2` | `3ae6c65` | 5 | 275.1 MB | 1 (8.6 MB) | 3 | — | 121.4 | 144.9 |
| `p25b-post-3` | `3ae6c65` | 5 | 275.1 MB | 2 (17.2 MB) | 2 | — | 124.9 | 148.4 |

The logical bytes are 2.46 MB in every run, so 1 MB of written bytes adds 0.41 to either figure.

- **What does not change.** In every run: WAL bytes (6.0 MB; WAL only 2.44), logical bytes, the 59
  checkpoints, 10 flushes, 12 memtable run merges, the index file bytes (2.19 MB in the window,
  4.39 MB with debt), and the debt step's run bytes (29.55 MB row tree, 55.67 MB both trees). The
  LSM shape at the end is also the same. Flush bytes are 6.56–6.66 MB post against 6.97–7.08 MB
  pre (−5 %).
- **The segment files (decision 15(a), intended).** Pre writes 6.78 MB of `items_p` segment files
  in the window and 7.04 MB more in the debt step. Post writes none. This lowers the window figure
  by 2.75 and the with-debt figure by 5.6.
- **Push-downs (run-to-run spread, both commits).** Each level-0 push-down inside the window
  writes ≈ 25.9 MB, which adds 10.5. The count is 4, 5, 5 and 6 on Phase 25a's code, and 6, 5 and 5
  on Phase 25b's. `p25-post-5` (`eac3fe1`) had 6 push-downs, and its 157.6 is within 1.1 of
  `p25b-post-1`'s 158.7. A10c changed only the column-primary fetch path and the column fraction.
  `wa-lsm-100`'s table is a row-primary LSM table, and the pre reader scanned the projection, not
  the column fetch. So A10c does not explain any of this spread; `p25-post-5` is simply a fourth
  Phase 25a sample of it. The phase-24-era pre (`p25-pre-1..3`, `aba5f69`) had 4, 5 and 4.
- **L1 merges (differ by commit, reported).** Every run makes eight merges or trivial moves.
  In `p25-post`, four are trivial moves, and none of the four merges has a level-1 input. In
  `p25b-post`, one or two of the trivial moves become merges of a level-1 run (4 → 2 or 3
  trivial moves, 4 → 5 or 6 merges). Each rewrites ≈ 8.6 MB, which adds 3.5. `p25-pre` had one
  such merge in every run (5 merges, 3 trivial moves). With the same end shape and the same debt in every
  run, this is a difference in which moves find an overlap when they are picked, not more owed
  work. Phase 25b changed no LSM or compaction code. Its workload difference 15(a) also changes
  the reader mix: the scan reader is gone, the readers make 30 × more operations (9.3–9.5 M point
  reads, 2.3–2.4 M facet counts), the snapshot pin p99 falls from 27–29 ms to 1.5 ms, and the
  index makes 5 770–5 790 prune installs instead of 4 620–4 660. This plausibly shifts compaction
  timing, but the data does not prove it.
- **The decomposition checks out.** Starting from `p25-post-5` (6 push-downs, no L1 merge), add
  two L1 merges (+7.0) and remove the segment files (−2.75 window, −5.6 with debt). That predicts
  135.5 and 159.0 for `p25b-post-1`, against the measured 135.2 and 158.7. The medians differ by
  1.034 × (window) and 1.009 × (with debt).
- **For P2 criterion 6.** The figure is quantized by in-window compactions, ≈ 10.5 per push-down,
  so a single 600-s run cannot be read to better than about ± 10. Phase 26's equal-work protocol
  (row 38) replaces it as the gate.

## Peak RSS (reported)

Medians of three, MiB (`/usr/bin/time`'s maximum resident set size):

| Command | Pre | Post | × | Note |
| --- | --- | --- | --- | --- |
| `lsm-reads` | 1 978 | 1 988 | 1.005 | |
| `latency-lsm` (index) | 1 216 | 1 204 | 0.990 | |
| `eshop-nvme` | 726 | 714 | 0.983 | |
| `eshop-paced-nvme` | 473 | 473 | 0.999 | |
| `facet-sel` | 1 872 | 1 833 | 0.979 | |
| `wa-lsm-100` | 1 319 | 1 713 | 1.298 | the harness's latency samples (below) |
| `eshop-analytics` | 2 236 | 123 | 0.055 | row 33(d)'s loader, not 25b |

- **`wa-lsm-100`.** The harness keeps every sample as a `Duration` (16 bytes) in a `Vec` per
  operation. Post's readers recorded about 9.5 M point reads and 2.4 M facet counts, against
  0.3 M, 0.08 M and 0.04 M in pre. With capacity doubling, those vectors take about 335 MB post
  against about 12 MB pre, which accounts for ≈ 320 MB of the 394 MiB (413 MB) rise. The rest is
  not attributed. The engine's version backlog (1.04 M), block cache and memtables are the same.

## Deleted lines (exit 10, reported)

`git diff --shortstat c523f29~1 cab8eaa -- crates/` (items B1–B5): 111 files changed, 3 325
insertions, 13 762 deletions (spec note 19). The `p25b-post` commit `3ae6c65` adds only docs to
`cab8eaa`.
