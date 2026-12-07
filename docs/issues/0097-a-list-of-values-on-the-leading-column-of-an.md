---
id: ISS-0097
title: "A list of values on the leading column of an ordered index is a seek per value"
status: planned
priority: P2
milestone: MS-0014
depends: []
split-from: ISS-0091
created: 2026-12-04
---

# ISS-0097 — A list of values on the leading column of an ordered index is a seek per value

## Goal

- A list of values on the leading column of an ordered index (`WHERE dim_id IN (3, 7, 9)
  ORDER BY ... LIMIT`) is not an index read: the planner takes an equality prefix of one
  value only, so the statement scans the table (ISS-0091 made the primary-key case point
  lookups; a bitmap-indexed column already takes a bitmap scan).
- Reference: SQLite seeks the index once per list value (`refs/sqlite/src/wherecode.c`,
  `codeINTerm`).
- When closed: such a list reads the index range of each value (in order of the values, so
  an `ORDER BY` on the index's columns can still stop early when the statement's order
  allows a merge), the conjunct leaves the residual, and the cost rule that weighs an
  unbounded ordered read against a scan applies to the sum of the ranges. Tests against the
  reference evaluator on every storage.
