---
id: ISS-0100
title: "LIKE is tested in the columnar scan on the stored text"
status: planned
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0089
created: 2026-12-04
---

# ISS-0100 — LIKE is tested in the columnar scan on the stored text

## Goal

- A `LIKE` with a literal pattern over a column of a column-primary table is a residual:
  the scan builds every row's string (an allocation and a copy each) and the executor
  tests it. After ISS-0089 the test itself is a fifth of the statement: in the session's
  [engine comparison](../experiments/engine-comparison.md), `LIKE '%kiba%'` over 1M long
  texts takes 126 ms, of which 107 ms is the scan of the column (DuckDB: 35 ms).
- The same holds for any predicate on a text column that is not a range (`NOT LIKE`,
  `<>`, a function of the text): the class is a text predicate that few rows pass.
- When closed: the scan tests such a predicate on the chunk's stored bytes (a dictionary
  chunk once per entry) and builds only the strings of the rows that pass; the planner
  drops the conjunct from the residual; results equal the residual's on random data.
