---
id: ISS-0125
title: "A predicate's UPDATE and DELETE read each row a second time by its key"
status: done
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0122
created: 2026-12-06
closed: 2026-12-06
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

## Outcome

- Added `Txn::row_id_by_pk` (checking `RowCache` in `LsmAuthority::key_owner` without decoding
  the row), batched `Txn::update_batch_with` (logging `Patch` records and skipping redundant
  index key encoding when no indexed column changes on tables without unique indexes),
  `Txn::delete_batch`, and one-pass `Txn::update_rows_where` / `Txn::delete_rows_where` backed
  by `TableReader::scan_rows_filtered` (`MergeCursor::new_lazy` with coalesced span reads,
  cache-bypassing `block_from`, and projected `value_columns_into` filter checks before full-row
  decoding).
- Added `exec::matching_row_ids` and `plan_dml_target` in `rizzdb-query`: single-PK DML avoids
  pre-reading the row; full-table predicate DML on row-primary tables runs in a single scan
  pass without re-reading evicted blocks; column-primary and index-backed predicate DML collect
  matching `RowId`s directly (with zero row-tree reads on covering `OrderedIndex` scans) and
  batch-fetch in sorted `RowId` order; `UPDATE` pre-binds assignment expressions once and writes
  WAL `Patch` records.
- Measured on 1M-row `facts` (`/dev/shm`, 2-vCPU VM, median of 3 runs matching `compare.py`):
  - `update 1 % by predicate`: column-primary **212.1 ms → 110.7 ms** (cold first run
    **493.0 ms → 125.8 ms**, warm **92.8 ms**; SQLite **160.9 ms**); row-primary
    **626.3 ms → 547.6 ms** (cold **891.7 ms → 547.6 ms**).
  - `delete 1 % by predicate`: column-primary **375.3 ms → 144.4 ms** (min **115.9 ms**;
    SQLite **406.0 ms**); row-primary **780.7 ms → 580.6 ms** (cold **1118.0 ms → 555.3 ms**).
  - Indexed predicate `UPDATE` (~1,000 rows on `dim_id`): **8.6 ms** column / **14.4 ms** row.
  - Regression coverage added in `crates/rizzdb-query/tests/sql.rs`
    (`predicate_update_and_delete_across_row_and_column_storage_with_indexes_and_overlay`).

