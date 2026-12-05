---
id: ISS-0119
title: "The groups of an aggregation keep hash, key and aggregate states in arrays of their own"
status: planned
priority: P3
milestone: MS-0008
depends: []
split-from: ISS-0114
created: 2026-12-05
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
