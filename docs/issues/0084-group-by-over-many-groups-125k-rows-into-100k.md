---
id: ISS-0084
title: "GROUP BY over many groups: 125k rows into 100k groups take 85-105 ms on one vCPU"
status: planned
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0068
created: 2026-12-04
---

# ISS-0084 — GROUP BY over many groups: 125k rows into 100k groups take 85-105 ms on one vCPU

## Goal

- The demo's top-products query groups 125k order lines by product (about 100k groups), sums
  two columns, sorts and keeps 10. Its aggregate phase takes 85-105 ms on one Cloud Run vCPU
  (job run `an-5ee1137-1`; 104 ms in the session) and charges 18.8 MB, about 0.8 us and
  150 bytes a row. The scan of the same rows takes 15 ms.
- It is most of the analytics page's warm time (157 ms on the deployed demo) and a third of
  its first request (293 ms against E2's 300 ms: the margin is thin).
- When closed: the cost is profiled first on a reference (DuckDB, the same data and query, in
  the session) and on data other than the demo's (few groups, all-distinct groups, text
  keys); then the hash aggregate's per-row cost with many groups is cut, or the issue records
  why it cannot be.

## Notes

- 2026-12-05, after ISS-0109 (a group is found by its row's stored values, keys are typed
  columns, the top groups are selected without a sort of all): the comparison's 1M rows
  into 100k groups by a text and an integer key over a join take 317 ms against DuckDB's 40
  with one thread; 1M groups by two integers 417 ms against 66. Of the join statement's
  stack samples about half are the probe of the table of groups, one per row (the table's
  entry, the group's key slots and, for a text key, the row's own string are each a cache
  miss). References probe a batch at a time against keys stored in rows beside their hash.
