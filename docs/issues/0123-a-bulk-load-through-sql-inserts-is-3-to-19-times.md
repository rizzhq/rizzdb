---
id: ISS-0123
title: "A bulk load through SQL inserts is 3 to 19 times slower than the references' loads"
status: done
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0095
created: 2026-12-05
closed: 2026-12-06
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
- 2026-12-06, the phases measured with the files in memory (so no sync is in them; the
  first profile's shares of syncs were this session's disk), row-primary / column-primary,
  s: the inserts 9.8 / 9.9, `compact_table` of the large table 6.2 / 4.5, waiting for the
  three index builds 1.7 / 8.8; without indexes the compaction is 2.3 / 4.4. The bench VM
  loads in 14.5 s on both of its disks, so the load is bound by the processor there too.
  ISS-0127 took the compaction of row-primary tables to 0.7–1.9 s; ISS-0128 is the index
  builds. What is left for this issue is the inserts: the statement, the write set, the
  log record, the memtable and its flush.

## Outcome

- Added `Engine::bulk_load` and public `Database::bulk_load<I>(&self, table: &str, rows: I)`
  in `crates/rizzdb-txn` and `crates/rizzdb`, and wired `rizzdb-sqlbench load` to stream
  TSV rows directly through `Database::bulk_load` (no per-row SQL prepare/execute, no WAL
  append, no memtable build, and no post-load `compact_table` rewrite).
- On an empty LSM or column-primary table with no indexes and no persisted derived bitmap
  entries:
  - Runs `checkpoint_flushing()` first to advance all prior work cleanly to `t0`.
  - Validates every row against the table schema (`check_row`), computes `live_bytes`,
    streams rows directly into deep-level (`LEVELS - 1`) `Tree::Rows` runs using the deep
    level's group bounds (`Origin::Compaction`), collects `(Key, u64)` pairs, skips sorting
    when keys are already strictly ascending (otherwise sorts and rejects duplicates), and
    writes `Tree::Keys` runs at `LEVELS - 1`.
  - Atomically publishes the runs through a `ManifestEdit` (`Checkpoint` + `AddL0Runs` /
    `ApplyLevelEdit` or initial `Replace` + `RaiseReplayFrom` for other tables), rotates
    the WAL to a new segment starting at `load_ts + 1` via `WalWriter::advance_to(load_ts)`,
    and publishes the live `LsmRoot` under `CommitState::bulk_gate` without inverting the
    `COMMIT` / `MANIFEST` lock order.
  - Any error retires all allocated temporary files cleanly and leaves the table untouched.
  - Non-empty tables, indexed tables, tables with dropped columns, or non-LSM storage fall
    back to 5,000-row batched transactions.
- Measured on 1M-row `facts` + 100k `big_dims` + 1k `dims` + 3 secondary indexes on `/dev/shm`
  (2-vCPU VM; baseline SQLite 15.30 s):
  - Row-primary: `load_s` **4.67 s** (down from 9.8 s inserts + 6.2 s compact = 16.0 s),
    indexes **5.24 s**, settle **0.0001 s**, total **9.93 s** (baseline 16.34 s).
  - Column-primary: `load_s` **6.14 s** (down from 9.9 s inserts + 4.5 s compact = 14.4 s),
    indexes **4.58 s**, settle **0.0004 s**, total **10.72 s** (baseline 24.54 s, **2.3×**
    faster).
- Added `crates/rizzdb/tests/bulk_load.rs` covering row/column reopen, post-bulk WAL replay,
  index builds, MVCC snapshot isolation, atomic error cleanup, fallback paths, and
  `RIZZDB_LSM_TINY=1`.


