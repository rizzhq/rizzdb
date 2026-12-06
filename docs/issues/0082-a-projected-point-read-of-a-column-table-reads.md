---
id: ISS-0082
title: "A projected point read of a column table reads only its columns, not the whole row for the row cache"
status: done
priority: P2
depends: []
split-from: ISS-0068
created: 2026-12-04
closed: 2026-12-06
---

# ISS-0082 — A projected point read of a column table reads only its columns, not the whole row for the row cache

## Goal

- `get_by_key_projected` of an LSM table with the row cache enabled reads the whole row at
  the current snapshot, to fill the cache (`crates/rizzdb-txn/src/lsm/read.rs`). On a
  row-primary table the row is one block either way. On a column-primary table it is one
  chunk per column: a read of 3 of 23 columns makes 23 chunk reads, and since ISS-0068 those
  chunks lie in up to as many places of a cluster (hinted together, but all read).
- Figure (ISS-0068, the demo's products table, a cold instance): one row by key makes 24 file
  reads in 7 file regions, 38-50 ms as a first request.
- When closed: a projected point read of a column-primary table reads the chunks of the
  columns asked for; what the row cache then holds (nothing, or projected rows) is decided
  with a measurement of warm point reads on a table of each kind, not only the demo's.

## Outcome

- `LsmAuthority::get_by_key_projected` (`crates/rizzdb-txn/src/lsm/read.rs`) skips full-row
  `RowCache` fill on `TableStorage::Column` tables when a strict subset of live columns is
  requested, reading only the requested column chunks via `row_in_projected`. Full-row reads
  (all live columns) on column-primary tables and all reads on row-primary tables still
  populate `RowCache`.
- `Scan::RowPoint` (`crates/rizzdb-query/src/exec.rs`) now calls `get_by_pk_projected` with
  `plan.needed` instead of `get_by_pk`, matching `Scan::RowPoints` and `PreparedSql`.
- Decision on `RowCache` for projected column-table reads: keep `RowCache` for whole rows
  only (do not fill it on partial projections). Measured on 1M-row `facts` (16 columns,
  `/dev/shm`, 2-vCPU Linux VM):
  - Cold 1-column read (`SELECT flag FROM facts WHERE id = ...`, distinct groups): 5.68 ms
    (16 chunk reads) -> 0.040 ms (1 chunk read, 142x faster).
  - Cold 3-column read (`id, score, flag`, distinct groups): 0.387 ms vs 2.81 ms for `SELECT *`.
  - Warm 3-column repeat (same key, chunk-cache hit without `RowCache` fill): 0.020 ms on
    column-primary vs 0.050 ms on row-primary (and 0.029 ms on a `RowCache` hit after
    `SELECT *`).
- Regression test: `projected_point_read_on_column_table_reads_only_requested_chunks` in
  `crates/rizzdb-txn/tests/column_tables.rs`.
