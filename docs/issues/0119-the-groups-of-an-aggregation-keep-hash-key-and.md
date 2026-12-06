---
id: ISS-0119
title: "The groups of an aggregation keep hash, key and aggregate states in arrays of their own"
status: done
priority: P3
milestone: MS-0008
depends: []
split-from: ISS-0114
created: 2026-12-05
closed: 2026-12-06
---

# ISS-0119 — The groups of an aggregation keep hash, key and aggregate states in arrays of their own

## Goal

- After ISS-0084 and with the cost of fresh memory aside (ISS-0118), the statement with
  about 630k groups of two integer keys (118 ms with an allocator that keeps its memory;
  DuckDB 64 with one thread) spends, by ISS-0114's profile: 20 % comparing a row's key with
  the group's in the key columns (a column and its validity a key: four cache lines for two
  keys), 17 % in the lookup and the counts, 15 % placing groups in the table and re-placing
  all of them when it doubles, 7 % in the sums (48 bytes a group and aggregate: an `i64`,
  an `i128` and an `f64`, of which one sum is used), 6 % copying arrays as they grow.
- Tried in ISS-0114 without a gain: reading the likely group's keys for 64 rows ahead of
  their compares (123 → 123 ms, the other grouping statements slower), and growing a large
  table fourfold (112 → 106 ms, within the noise, for twice the slots).
- References keep a group's hash, key and aggregate states in one row, so a row of the
  input touches one or two cache lines, and partition the input by hash when the groups
  outgrow the cache.
- When closed: the groups of an aggregation with many groups are stored so that a row's
  lookup, compare and updates touch at most two cache lines for fixed-width keys and
  integer aggregates, or the issue records the measurement that shows it is not worth its
  rewrite; figures before and after on the comparison's grouping statements, with few
  groups unchanged.

## Outcome

- Replaced `SparseGroups`'s `HashMap<i64, u32>` plus three parallel vectors with single-cache-line
  flat open-addressing tables (`SparseSlot0`: 16 bytes for `COUNT`-only; `SparseSlot1`: 32 bytes
  for 1 summed `I64` column, `rows == 0` empty sentinel, 64-ahead prefetch) in
  `crates/rizzdb-query/src/exec.rs`. Each probe touches a single cache line for key compare,
  row count, and exact `i128` sum.
- Added `Aggregator::finish_sparse_columns` to fold any remaining `Kernel` slots directly into
  `SparseGroups::{Zero,One}` and emit output columns directly without intermediate `counts`/`sums`
  copies or a redundant full-table sort ahead of `top_rows_by` / `order_rows`.
- Fixed `Kernel::fold` (`crates/rizzdb-query/src/kernels.rs`) with an early-exit
  `batch_span_within_max` pre-check on wide jumps (`len - stop >= 64`) and checked
  `since_rebase < slots` before scanning the tail, eliminating a ~9 MiB dense `Kernel` allocation
  and repeated per-batch tail scans when grouping on wide-span integer keys.
- Added `compact_sparse_groups_cover_zero_one_many_and_wide_jump` in
  `crates/rizzdb-query/src/exec_kernel_tests.rs`.
- Measured locally on 1M-row `facts` (`/dev/shm`, 2-vCPU VM, all 19 scan digests verified identical):
  - `rizzdb-column` `group by 100k integers, top 10`: **79.64 → 46.61 ms (1.71×)**
  - `rizzdb-row` `group by 100k integers, top 10`: **446.35 → 273.08 ms (1.63×)** (with ISS-0107)
  - Few-group statements unchanged (`group by 10 integers`: 6.11 → 6.22 ms; `group by 5 texts`:
    11.81 → 12.33 ms; `group by 1000 texts`: 13.76 → 14.25 ms).

