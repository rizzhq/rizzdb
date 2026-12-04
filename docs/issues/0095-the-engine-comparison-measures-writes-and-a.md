---
id: ISS-0095
title: "The engine comparison measures writes and a mixed read and write load"
status: planned
priority: P1
milestone: MS-0008
depends: []
split-from: ISS-0085
created: 2026-12-04
---

# ISS-0095 — The engine comparison measures writes and a mixed read and write load

## Goal

- The [engine comparison](../experiments/engine-comparison.md) (ISS-0085) covers reads. Its load already shows a gap: 1M rows through SQL
  inserts in transactions of 5000 rows take 20–25 s in RizzDB against 1.5–6 s for the
  references' bulk loads, and the database is 255–396 MiB against 124–196 MiB.
- When closed: `scripts/bench/compare/compare.py` has a write class (single-row durable
  commits, batches, a bulk load, updates and deletes by key and by predicate) and a mixed
  class (serving reads while writes run, an analytic scan while writes run), each engine
  with the durability it would be deployed with, stated in the report; the results and the
  gaps are added to the comparison document, with an issue per gap.
