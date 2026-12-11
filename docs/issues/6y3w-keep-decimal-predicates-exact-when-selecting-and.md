---
id: ISS-6y3w
title: "Keep decimal predicates exact when selecting and mutating rows"
status: planned
priority: P0
milestone: MS-0026
depends: []
split-from: ISS-z1w5
created: 2026-12-11
---

# ISS-6y3w — Keep decimal predicates exact when selecting and mutating rows

## Goal

Prevent DECIMAL comparisons against fixed-point SQL literals from modifying unrelated rows.
[Astra's review](../reviews/2026-12-11-astra.md#decimal-row-selection) shows that equality
to 90071992547409.92 also selects, updates and deletes the adjacent .93 value in DECIMAL(18,2).
The original INSERT preserves both values. At ordinary prices, n + 0.20 = 0.30 misses a
DECIMAL(12,2) value of 0.10.

Preserve exact fixed-point values through expression parsing, type resolution, predicate
pushdown and execution. Compare SELECT, UPDATE and DELETE with PostgreSQL across literal,
explicit decimal cast and numeric parameter forms, positive and negative boundaries, indexed
and scan paths, and both layouts. Verify affected IDs, RETURNING, and surviving rows after
reopen. Check arithmetic result values and wire types as well.
