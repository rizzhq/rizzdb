---
id: ISS-0101
title: "A DISTINCT aggregate's set is dense for a small span of integers or codes"
status: done
priority: P3
milestone: MS-0008
depends: []
split-from: ISS-0092
created: 2026-12-05
closed: 2026-12-06
---

# ISS-0101 — A DISTINCT aggregate's set is dense for a small span of integers or codes

## Goal

- A `DISTINCT` aggregate hashes every row's (group, value) pair (ISS-0092): `COUNT(DISTINCT
  x)` over 1M integers of 1000 values takes 11 ms in the session's
  [engine comparison](../experiments/engine-comparison.md), of which the scan is 5 ms
  (DuckDB: 3.9 ms); over a text column of 1000 values 85 ms, most of it the scan's
  dictionaries (ISS-0099).
- The class: a distinct aggregate over a column of few values against many rows.
- When closed: integers within a small span and dictionary codes of one dictionary are
  marked in a dense table per group instead of a hash set, with the same results and the
  same charge to the query's memory; measured before and after.

## Outcome

- Replaced the unconditional `(u32, u64)` hash set in `Distinct`
  (`crates/rizzdb-query/src/distinct.rs`) with a per-group dense bitset (`DenseSeen`, up to
  65 536 span and 1 MiB total across groups) using overflow-proof biased `u64` keys, with
  transparent growth and spill-to-`FxMap` fallback and full memory budget charging
  (`crate::budget::charge`).
- Added `DictCache` to reuse `code -> text_key` mappings on `Arc::ptr_eq` across batches of a
  dictionary and carry over matching entries via a linear merge of sorted dictionaries across
  row groups.
- Added `Distinct::first_rows_whole` and `Aggregator::fold_whole_ungrouped`
  (`crates/rizzdb-query/src/exec.rs`) so ungrouped whole-batch `DISTINCT` aggregates skip
  per-batch `(0..n)` and `group_of` allocations.
- Measured on 1M-row `facts` (column-primary, `/dev/shm`, 2-vCPU Linux VM):
  - `COUNT(DISTINCT dim_id)` (1 000 ints): **14.41 ms -> 6.55 ms** (2.2x faster; min 6.22 ms).
  - `COUNT(DISTINCT grp)` / `SUM(DISTINCT grp)` (10 ints): **13.53 ms -> 5.81 ms / 5.77 ms**
    (2.3x faster).
  - `COUNT(DISTINCT qty)` (20 ints): **14.25 ms -> 6.59 ms** (2.2x faster).
  - `COUNT(DISTINCT pad4)` (200 dict): **26.77 ms -> 10.89 ms** (2.5x faster).
  - `COUNT(DISTINCT tag)` (1 000 dict): **12.78 ms**.
  - `COUNT(DISTINCT pad3)` (10 000 dict): **226.41 ms -> 133.26 ms** (1.7x faster).
  - `GROUP BY flag COUNT(DISTINCT grp)`: **23.71 ms -> 22.57 ms**.
- Unit tests: `dense_int_expand_negative_and_spill_to_hashed`,
  `dense_dict_reuses_arc_and_handles_multiple_groups`, and
  `dense_spills_when_many_groups_exceed_cap` in `crates/rizzdb-query/src/distinct.rs`.
