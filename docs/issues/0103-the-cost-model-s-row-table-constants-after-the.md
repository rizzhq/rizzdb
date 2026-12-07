---
id: ISS-0103
title: "The cost model's row-table constants after the projected full scan"
status: done
priority: P2
milestone: MS-0014
depends: []
split-from: ISS-0086
created: 2026-12-05
closed: 2026-12-07
---

# ISS-0103 — The cost model's row-table constants after the projected full scan

## Goal

- The planner's cost model chooses between a bitmap or ordered-index fetch and the full
  scan with constants measured when a row-primary table's full scan decoded every row
  (`ROW_SCAN_PER_ROW`, `ROW_FETCH_PER_ROW` in `crates/rizzdb-query/src/cost.rs`). Since
  ISS-0086 that scan decodes only the columns read and is 4–5 times cheaper, so the
  crossover (a bitmap up to about 70 % of the rows) favours the index where the scan is
  now cheaper.
- The class: a filter on an indexed column of a row-primary table that many rows pass.
- When closed: the constants are measured again by the method that set them (tables of
  few and many columns, not one dataset), the crossover tests updated, and the measurement
  recorded.

## Outcome

- Fixed two stale row-scan paths that still decoded full rows instead of projected columns:
  - `crates/rizzdb-query/src/facets.rs` (`scan_counts`, `facet_stream`): use `reader.table_columns` for all non-`Reference` storages (`TableStorage::Lsm` as well as `Column`), cutting row-primary `FacetPath::Scan` on `facet-sel` (100k rows) from 37.1–43.1 ms to 10.0–12.4 ms.
  - `crates/rizzdb-bench/src/experiments.rs` (`facet_sel`): compare bitmap against `AccessPath::TableColumns` (the actual planner alternative on row-primary LSM tables) rather than `AccessPath::Row`.
- Measured row-primary projected scan (`TableColumns`) vs bitmap fetch (`Index` / `FacetPath::Fetch`) in `--release` across 100k-row tables of varying widths and projections (median of 7 warm passes, `SimVfs`):
  - `narrow-4int-proj2` (4 Int64 cols, 2 projected): lookup crossover ~17 % (0.94× at 15 %, 1.30× at 25 %), facet+residual crossover ~23 % (0.75× at 15 %, 1.06× at 25 %).
  - `medium-6col-1txt-proj2` (5 Int64 + 1 Text, 2 projected): lookup crossover ~16 % (0.99× at 15 %, 1.21× at 25 %), facet+residual crossover ~22 % (0.70× at 15 %, 1.09× at 25 %).
  - `wide-16col-6txt-proj2` (10 Int64 + 6 Text, 2 projected): lookup crossover ~26 % (0.97× at 25 %, 1.15× at 35 %), facet+residual crossover ~29 % (0.92× at 25 %, 1.08× at 35 %).
  - `wide-16col-6txt-proj8` (16 cols, 8 projected): lookup crossover ~31 % (0.94× at 25 %, 1.04× at 35 %).
  - `wide-16col-6txt-proj12` (16 cols, 12 projected incl. 4 Text): lookup crossover ~37 % (0.98× at 35 %, 1.10× at 50 %).
  - `facet-sel --rows 100000 --iterations 7` (`sel_row`, 6 cols): lookup crossover between 15 % (`0.963×`) and 25 % (`1.305×`); `counts+residual` crossover between 15 % (`0.752×`) and 25 % (`1.152×`).
- Recalibrated row-primary weights in `crates/rizzdb-query/src/cost.rs` with per-column decode terms matching projected row scans: `ROW_SCAN_PER_ROW = 0.15`, `ROW_SCAN_PER_COL = 0.05`, `ROW_FETCH_PER_ROW = 1.60`, `ROW_FETCH_PER_COL = 0.08`, `ROW_FACET_FETCH_OVERHEAD = 0.15`. Worst-case `auto / fastest` across all 66 sweep points is `1.090×`.
- Re-running `facet-sel --rows 100000 --iterations 7` confirms `auto above 1.25x the fastest at: none` on all three row sweeps (`lookup`, `counts`, `counts+residual`): at 50 %, `lookup` drops from `28.93 ms` (old `Index` choice) to `10.79 ms` (`TableColumns`, `1.005×` of fastest), and `counts+residual` drops from `41.18 ms` (old `Fetch` / unprojected `Scan`) to `12.35 ms` (`Scan`, `0.997×` of fastest).
- Updated crossover unit and planner tests in `crates/rizzdb-query/src/cost.rs`, `crates/rizzdb-query/tests/bitmap_planner.rs`, `crates/rizzdb-query/tests/query.rs`, and `crates/rizzdb-query/tests/facet_paths.rs`.

