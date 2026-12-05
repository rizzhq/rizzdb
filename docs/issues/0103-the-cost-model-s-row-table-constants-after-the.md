---
id: ISS-0103
title: "The cost model's row-table constants after the projected full scan"
status: planned
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0086
created: 2026-12-05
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
