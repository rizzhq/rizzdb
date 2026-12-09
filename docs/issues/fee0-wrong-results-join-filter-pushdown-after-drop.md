---
id: ISS-fee0
title: "Wrong results: join filter pushdown after DROP COLUMN, and JSON float text differing by physical representation"
status: planned
priority: P0
depends: []
split-from: ISS-w2e6
created: 2026-12-09
---

# ISS-fee0 — Wrong results: join filter pushdown after DROP COLUMN, and JSON float text differing by physical representation

## Goal

Two access paths return different rows for the same snapshot ([the review](../reviews/2026-12-09-fable.md), findings D1, B2, D2; all
reproduced).

- **D1:** after `ALTER TABLE … DROP COLUMN`, a single-table predicate of a join is pushed into
  the scan with positional column numbers that the scan reads as storage slots: the filter is
  applied to another column (`WHERE a.z = 5` returns the row with `y = 5`).
- **B2:** a JSON float is rendered `10.0` from the memtable and `10` from a shredded chunk or
  the JSON bitmap index: `JSON_TEXT(doc,'$.price') = '10.0'` counts 10,000 rows before a
  compaction and 0 after.
- **D2:** a delete-only transaction commits into a table dropped meanwhile.

When this closes: these queries return the scan's rows on every path, and the SQL
differentials include `ALTER TABLE` and JSON floats across flush and compaction.
