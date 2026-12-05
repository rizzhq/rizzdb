---
id: ISS-0112
title: "A key range of a column-primary table reads its rows one by one, each a row of values"
status: planned
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0111
created: 2026-12-05
---

# ISS-0112 — A key range of a column-primary table reads its rows one by one, each a row of values

## Goal

- A statement over a range of the primary key of a column-primary table walks the key tree
  and reads the rows by one batched point read (`LsmAuthority::key_chunk`, `rows_in`): each
  row is found in its group and built as a row of values (`Touched::value`), every column
  of it when the statement names none. The batch of typed columns a fetch by row id gives
  (`columns_in`, `multi_point_read_columns`: a gather per touched group) is not used.
- Measured (2026-12-05, the comparison's 1M rows of 15 columns, the session, min of 100
  runs, ms):

  | statement | column | row | DuckDB (1 thread) | SQLite |
  |---|---|---|---|---|
  | `COUNT(*) WHERE id BETWEEN 100000 AND 110000` | 20.0 | 2.3 | 0.68 | 0.25 |
  | `SUM(amount)` over the same range | 20.4 | 2.4 | | |
  | `id, tag, label WHERE id BETWEEN 400000 AND 401999` | 4.2 | 0.7 | 1.5 | 1.4 |

  A profile of the count (100 samples): 77 in `Touched::value` (a `Vec<Value>` per row, the
  text columns' strings checked and allocated).
- The class: reads of a key range of a column-primary table (`BETWEEN`, `<`, `>` on the
  primary key, a key prefix), with any projection; a join's inner side by key ranges.
- When closed: a key range of a column-primary table reads only the columns the statement
  needs, gathered per group into typed columns where the groups are clean, and the issue
  records the three statements before and after on both storages.

## Behavior

- A key range read of a column-primary table with a column projection
  (`Projection::Columns`, what a query's scan asks for) walks the key tree as before, then
  reads the owners' rows by the fetch a read by row ids uses (`columns_in`): the columns
  asked for only, gathered typed per touched group where the group is clean and dense, per
  key elsewhere (a memtable row, a group with tombstones or versions). The rows come in key
  order: where the keys' row ids do not ascend, the fetch is by ascending id and the batch
  is put back into key order.
- An owner without a visible row is the error it was (`SnapshotTooOld` or
  `StorageCorrupted`, the first such key's).
- Row-primary tables, a `Projection::Rows` read and a table with a row cache read as before.
- No statement's result changes; the work bound of a chunk (`max` keys a hold) is the same.

## Tests

- `rizzdb-txn`: for random tables (column-primary; inserts in key order and out of it,
  updates, deletes, flushes between, a memtable on top) and random key ranges and
  projections (none, one, several columns, a dropped column), the key range read with
  `Projection::Columns` equals `Projection::Rows` shaped to the same columns, in order, at
  chunk bounds of 1, 7 and 1 000.
- `rizzdb-query` `sql`: `COUNT(*)`, an aggregate and a text column over key ranges of a
  column-primary table equal the rows kept by hand, after updates and deletes.
- The model and differential tests cover key ranges on both storages unchanged.
