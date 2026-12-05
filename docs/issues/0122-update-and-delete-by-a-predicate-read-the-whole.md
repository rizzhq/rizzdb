---
id: ISS-0122
title: "UPDATE and DELETE by a predicate read the whole table into memory"
status: planned
priority: P0
milestone: MS-0008
depends: []
split-from: ISS-0095
created: 2026-12-05
---

# ISS-0122 — UPDATE and DELETE by a predicate read the whole table into memory

## Goal

- ISS-0095's measurement: an UPDATE or DELETE whose filter is not `pk = literal` calls
  `Txn::scan`, which returns every row of the table as a `Row`, then evaluates the filter
  row by row. On 1M rows of 16 columns an UPDATE of 121 rows takes 1.9 s and 685 MiB of
  memory; 1 % of the rows 2.1 to 2.9 s (DuckDB 14 ms, SQLite 0.2 s). The memory grows with
  the table, not with the rows changed: a resource bound is missing (hence P0).
- The class: every UPDATE and DELETE by a predicate other than the primary key's equality,
  on a table of any storage: by a range, by an indexed column, by `IN`, by several
  predicates.
- When closed: the statement finds its rows as a SELECT with the same filter would (the
  planner's access path: an index, key ranges, the columnar scan with pushed predicates),
  in batches, so its memory is bounded by the rows it changes (its write set) and a batch,
  not by the table; figures before and after for 1 row, 1 % and all rows, row-primary and
  column-primary, with an index and without.
