---
id: ISS-0114
title: "GROUP BY over 100k to 1M groups is still 2 to 3 times DuckDB's time"
status: planned
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0084
created: 2026-12-05
---

# ISS-0114 — GROUP BY over 100k to 1M groups is still 2 to 3 times DuckDB's time

## Goal

- After ISS-0084 the engine comparison's many-group statements over 1M rows of a
  column-primary table take (one thread, warm, ms; DuckDB with `threads=1`): two integer
  keys into 1M groups 190 (DuckDB 64); a join with a text and an integer key into 100k
  groups, the first 10 by a sum, 93 (41); a text and an integer key into 10 000 groups 36
  (19); one integer key into 100k groups, the first 10, 48 (25). On a row-primary table the
  same statements take 380 to 460 ms, most of it the row scan (ISS-0107).
- Each row still costs a probe of the table of groups, a compare against the group's key in
  the key columns (a second cache miss with many groups) and an update of each aggregate's
  slot in a vector of its own (a miss an aggregate). References keep a group's hash, key
  and aggregate states in one row and update the states of a batch aggregate by aggregate.
- When closed: the statement with 1M groups is profiled (which of the probe, the key
  compare, the aggregate updates and the result's order is the time), the largest part is
  cut for every aggregation with many groups, or the issue records why not; figures before
  and after on the comparison's grouping statements and on few groups (no regression).
