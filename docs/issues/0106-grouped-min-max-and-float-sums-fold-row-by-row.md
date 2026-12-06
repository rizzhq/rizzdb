---
id: ISS-0106
title: "Grouped MIN, MAX and float sums fold row by row"
status: done
priority: P3
milestone: MS-0008
depends: []
split-from: ISS-0094
created: 2026-12-05
closed: 2026-12-06
---

# ISS-0106 — Grouped MIN, MAX and float sums fold row by row

## Goal

- Aggregates without GROUP BY fold a batch's columns in place (ISS-0094). With GROUP BY the
  typed kernel covers `COUNT` and `SUM` of integers by one integer key; `MIN`, `MAX`, a float
  `SUM` or `AVG`, and any aggregate by a text key or by two keys go through the per-row fold:
  a list of rows, a group per row, a validity test and a 128-bit add per value (about 22
  instructions a value for a sum, 24 for an extreme).
- When closed: `MIN` / `MAX` of integers and floats and float sums are folded by the typed
  kernel's groups (or by the dictionary codes of a text key) without the row list, with the
  figure before and after on the engine comparison's GROUP BY statements and a statement with
  `MIN` / `MAX` by a key. Related: ISS-0084 (many groups).

## Outcome

- Added whole-batch typed `accumulate_whole` (covering `Int64`, `Float64`, and non-NULL `COUNT`)
  and `Extremes::accumulate_whole` in `crates/rizzdb-query/src/kernels.rs`.
- Initialized unset `Extremes::I64` / `Extremes::F64` slots to exact identity extremes
  (`i64::MAX` / `i64::MIN`; `F64::new(f64::NAN)` / `F64::new(f64::NEG_INFINITY)` under ADR-0010
  total order) with an `unset` counter so once all active groups have seen a non-NULL value,
  whole-batch non-NULL `MIN`/`MAX` folds run branchlessly without touching `valid[]` or a row
  index list.
- Added zero-allocation `Aggregator::fold_whole_grouped` (`crates/rizzdb-query/src/exec.rs`)
  with a reusable `group_buf` and direct-indexed group caches (`DENSE_GROUP_MAX = 65_536`) for
  1-key `Dict`, 1-key `I64`, 2-key `(I64, Dict)`/`(Dict, I64)`, and 2-key `(I64, I64)`.
- Added `dense_grouped_extremes_and_float_sums_match_oracle` in
  `crates/rizzdb-query/src/exec_kernel_tests.rs`.
- Measured locally on 1M-row `facts` (`/dev/shm`, 2-vCPU VM, all 19 scan digests verified identical):
  - `rizzdb-column` `group by two keys` (`GROUP BY grp, status` with `MIN(amount), MAX(amount)`):
    **41.11 → 17.14 ms (2.40×)**
  - `rizzdb-row` `group by two keys`: **591.51 → 322.54 ms (1.83×)** (with ISS-0107)
  - Other comparison `GROUP BY` statements on `rizzdb-column`: `group by 10 integers` 6.11 → 6.24 ms,
    `group by 5 texts` 11.81 → 12.35 ms, `group by 1000 texts` 13.76 → 14.69 ms,
    `group by 100k integers, top 10` 79.64 → 47.16 ms.

