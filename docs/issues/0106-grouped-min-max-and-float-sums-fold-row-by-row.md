---
id: ISS-0106
title: "Grouped MIN, MAX and float sums fold row by row"
status: planned
priority: P3
milestone: MS-0008
depends: []
split-from: ISS-0094
created: 2026-12-05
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
