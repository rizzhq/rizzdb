---
id: ISS-0123
title: "A bulk load through SQL inserts is 3 to 19 times slower than the references' loads"
status: planned
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0095
created: 2026-12-05
---

# ISS-0123 — A bulk load through SQL inserts is 3 to 19 times slower than the references' loads

## Goal

- ISS-0095's measurement: the comparison's three tables (1M, 100k and 1000 rows, three
  secondary indexes) load in 16 s (row-primary) and 25 s (column-primary) through SQL
  inserts in transactions of 5000 rows; ClickHouse loads the files in 1.3 s, DuckDB in
  3.4 s, SQLite in 6.2 s. RizzDB has no other way to load.
- The class: the first load of a database, a restore from an export, a nightly import.
- When closed: a profile of the load says where the time goes (the SQL text, the write
  set, the log, the memtable, the flushes and compactions, the indexes); decided and
  measured: what a load may skip or batch without giving up a crash's guarantees (rows
  sorted and written as runs directly, indexes built after), and whether it is a statement
  (`COPY`), an API or the existing insert made faster.

## Notes

- 2026-12-06, a first profile (the development session, row-primary, the machine busy
  with other work, so the shares count, not the seconds): the rows' inserts take about 12 s
  of 16 without indexes (23 with the three: their builds and the compaction are the rest).
  Of the insert phase's samples the commit is two thirds: the log's append with a sync of
  each new segment (a transaction of 5000 rows is about a third of a segment) 20 %, the
  commit's own sync and its wait 25 %, the apply to the memtable 15 %; the statement of a
  row (`execute_prepared`) is a fifth, reading the file a tenth. The load is bound by the
  log and the memtable, not by SQL: a path that writes sorted runs directly (no log, no
  memtable) is where the references' times are.

