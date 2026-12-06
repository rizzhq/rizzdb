---
id: ISS-0128
title: "An index build reads whole rows chunk by chunk to take the index's columns"
status: done
closed: 2026-12-06
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0123
created: 2026-12-06
---

# ISS-0128 — An index build reads whole rows chunk by chunk to take the index's columns

## Goal

- The backfill of an ordered index (`CREATE INDEX` on a table with rows) reads the table
  1024 rows a step, each step opening a new scan after the last row and decoding whole
  rows, and takes the index's one to three columns from them. ISS-0123's profile, three
  indexes over 1M rows of 16 columns after a load: 3.4 s on a row-primary table, 8.8 s on a
  column-primary one (which builds every row from 16 column chunks); about half of a
  build's samples are the scan.
- The class: `CREATE INDEX` on any table that has rows, and so the end of every load.
- When closed: a build reads only the index's columns, through the scan the queries use,
  and the read goes on between the steps instead of being opened again.

## Behavior

- The entries an index gets are the same: a row's tuple is the values the reader's
  definition gives for the index's columns (a row stored before a column was added reads
  the column's default, as `Row::slot` gives it).
- A build keeps its read between steps. The read holds the table's files of the moment it
  was opened (no lock, no memtable beyond that moment's), so files a compaction replaces
  during a build are deleted when the build's scan ends, as for a long query.
- A step is still at most the work bound of rows; a failed step drops the read with the
  attempt, and the next attempt opens a new one.

## Tests

- An index built over rows of two shapes (stored before and after `ADD COLUMN` with a
  default) on the added column answers a query by the default with the old rows, on both
  storages.
- The existing build tests: read errors counted as failed attempts (the fault now arrives
  through the kept read), unique validation, drops during a build, the differentials.

## Outcome

- Delivered: `TableReader::scan_columns_owned` (implemented on `LsmAuthority` and
  `FaultyTable`), `OrderedIx::columns` / `OrderedIx::entry_of`, and `Phase::Scan` in
  `rizzdb-txn/src/build.rs` holding a single columnar scan of only the index's columns
  between steps instead of reopening a whole-row scan every work batch.
- Added `an_index_built_over_rows_of_two_shapes_holds_the_added_columns_default` in
  `crates/rizzdb/tests/facade_and_server.rs` covering rows written before and after
  `ALTER TABLE ... ADD COLUMN ... DEFAULT`, updates, and deletes on both `Row` and `Column`
  storages.
- Measured in `/dev/shm` on the comparison's 1M + 100k + 1000-row load (2 vCPU session VM,
  `rizzdb-sqlbench load` with three ordered indexes on `facts`): `indexes` phase 4.58 s
  (row-primary, `compact` 1.95 s, total 19.9 s) and 4.89 s (column-primary, `compact` 7.11 s,
  total 24.6 s) — column-primary index builds no longer materialize all 16 columns and match
  row-primary build speed.
- Gates: `cargo fmt --all --check`, both clippy runs, `cargo xtask check-disallowed`,
  `scripts/records.py check`, `cargo nextest run --workspace --profile ci` (1429 passed).

