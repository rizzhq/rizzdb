---
id: ISS-0050
title: "Order and limit pushed into a grouped aggregate"
status: planned
priority: P1
milestone: MS-0008
depends: [ISS-0052]
split-from: ISS-0044
created: 2026-12-03
---

# ISS-0050 — Order and limit pushed into a grouped aggregate

## Goal

- A grouped aggregate under `Sort` + `Limit` nodes (a CTE) builds every group's output row
  (100k groups, ~50 ms) before ten are kept: push the order and limit into the aggregate.
- General case: a top-N over any grouped aggregate with many groups.
