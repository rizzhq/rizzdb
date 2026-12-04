---
id: ISS-0074
title: "MIN and MAX of an indexed column from the index's ends"
status: planned
priority: P3
milestone: MS-0008
depends: []
created: 2026-12-04
---

# ISS-0074 — MIN and MAX of an indexed column from the index's ends

## Goal

`MIN(col)` or `MAX(col)` with no filter reads every row even when `col` is the primary key
or has an ordered index (the demo's start reads `MAX(id)` of two tables, about 0.75 G
instructions cold, ISS-0046). An ordered index or the primary key holds the answer at its
first or last live entry.

When the issue closes, such an aggregate is answered from the index's end (skipping entries
not visible at the snapshot), for every table with such an index, and the plan shows it.

From the suggestion box (2026-12-03).
