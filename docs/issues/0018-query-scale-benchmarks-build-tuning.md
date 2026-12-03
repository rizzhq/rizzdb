---
id: ISS-0018
title: "Query/scale benchmarks & build tuning"
status: planned
priority: P2
milestone: MS-0008
depends: [ISS-0003]
---

# ISS-0018 — Query/scale benchmarks & build tuning

## Goal

- Add e-shop join queries, DataFusion comparison, and orders-shaped larger-than-memory run
  (replacing P2 criterion 7's proxy).
- Evaluate `lto = "thin"` on the measurement host; compare row-primary vs. column-primary on
  the same workload, single-commit-section scaling, and column-primary key-tree overhead
  (~43 B/row).
