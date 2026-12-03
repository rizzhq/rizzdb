---
id: ISS-0047
title: "A streamed scan of a small row table through the block cache"
status: planned
priority: P1
milestone: MS-0006
depends: [ISS-0052]
split-from: ISS-0044
created: 2026-12-03
---

# ISS-0047 — A streamed scan of a small row table through the block cache

## Goal

- A streamed scan of a row table (`Txn::rows_columns`) does not fill the block cache and
  re-reads and re-decodes its blocks every time: the demo's `order_items` (125k rows) takes
  ~75 ms streamed against ~26 ms collected through the cache; the analytics request's scans
  are now most of its time. Decide what a streamed scan of a small table may cache.
- General case: repeated streamed scans of a table small against the cache, in any workload.
