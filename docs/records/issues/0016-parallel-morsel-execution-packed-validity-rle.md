---
id: IS-0016
title: "Parallel (morsel) execution, packed validity & RLE/DICT filters"
status: planned
priority: P1
milestone: MS-0010
depends: [IS-0002]
---

# IS-0016 — Parallel (morsel) execution, packed validity & RLE/DICT filters

## Goal

- Single-threaded vs. parallel (morsel/partitioned) execution (closing the 4-thread DuckDB gap
  on 10 M analytics); batch validity representation (`Vec<bool>` vs. packed bitmaps, ADR-0009)
  and Arrow boundary decision; RLE/DICT encoded filters where workloads benefit.
