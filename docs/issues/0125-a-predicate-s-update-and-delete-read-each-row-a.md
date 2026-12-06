---
id: ISS-0125
title: "A predicate's UPDATE and DELETE read each row a second time by its key"
status: planned
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0122
created: 2026-12-06
---

# ISS-0125 — A predicate's UPDATE and DELETE read each row a second time by its key

## Goal

- After ISS-0122 an UPDATE or DELETE by a predicate selects the keys of its rows, then
  reads each row by its key and writes a whole-row image. On 1M rows, 1 % of them:
  UPDATE 348 ms row-primary and 126 ms column-primary (DuckDB 13, SQLite 214), DELETE 488
  and 286 ms (DuckDB 77, SQLite 412). A quarter of the row-primary time is the second
  read (the scan of a table larger than the cache leaves no block behind); the
  column-primary read of a full row by key reads a chunk per column.
- The class: every UPDATE and DELETE by a predicate of more than a few rows.
- When closed, measured each on its own: the statement's scan gives the row ids and the
  columns the assignments read (one read; the transaction's own writes overlaid as the
  scan does), the UPDATE writes a patch of the columns it sets (`Txn::update_columns`)
  where the log and the storage take one, the DELETE needs no row image beyond what the
  indexes ask for.
