---
id: ISS-919z
title: "Unify spilled write-set reads behind TxnOverlay and add Pebble-style metamorphic spill oracle"
status: done
priority: P0
milestone: MS-0044
depends: []
created: 2026-12-23
adrs: [ADR-0102]
closed: 2026-12-23
---

# ISS-919z — Unify spilled write-set reads behind TxnOverlay and add Pebble-style metamorphic spill oracle

## Goal

Once a large transaction spills its in-memory write set (`self.state.writes` moved into
`self.state.spilled` and cleared), multiple read paths ignore `self.state.spilled` completely:
`BatchStream::over` (`crates/rizzdb-txn/src/batch_stream.rs`), `scan_chunk` / `scan_chunks` /
`scan_range_chunks` / `scan_range_batch` / `scan_range_columns`
(`crates/rizzdb-txn/src/txn/read.rs`), `facets::own_rows` / `own_rows_for_plan`
(`crates/rizzdb-txn/src/facets.rs`), and `index/read.rs`. This silently violates read-your-writes
on SQL `SELECT` scans and allows foreign-key `DELETE FROM parent` (`matching_children` via
`scan_chunks`) to miss spilled child rows and commit orphaned children.

Inspired by FoundationDB (`refs/foundationdb/fdbclient/ReadYourWrites.{h,cpp}`, `RYWIterator`) and
Pebble (`refs/pebble/db.go` `Reader`, `batch.go` `SeqNumBatchBit`, `metamorphic/meta.go`
`RunAndCompare`):

1. Encapsulate `writes` and `spilled` behind a single private-field `WriteOverlay` / `TxnOverlay`
   abstraction exposing unified `get`, `contains`, `has_table_writes`, `table_overlay_entries`,
   and streaming merge access so no read path outside the overlay module can compile while reading
   only `self.state.writes`.
2. Route `BatchStream::over`, `scan_chunk*`, `scan_range_*`, `facets`, and `index/read` through
   the unified overlay (merging in-memory + spilled writes with newest-write-wins, or failing
   closed / falling back cleanly where an unspilled-only fast path is disallowed).
3. Add a Pebble-style metamorphic multi-config differential oracle running identical randomized
   transaction histories (point reads, SQL scans, PK/secondary/bitmap/JSON/FTS index scans, facets,
   savepoints, rollbacks, and FK parent/child DML) under `write_set_spill_bytes = 256` vs `4 MiB`
   (and row vs column storage), asserting byte-identical results and zero FK violations.
4. Record the `TxnOverlay` architectural invariant in a new ADR.

## Outcome

- Encapsulated `TxnMutableState`'s `writes` and `spilled` fields inside private-field
  `WriteOverlay` (`crates/rizzdb-txn/src/txn/overlay.rs`, `ADR-0102`) with streaming
  `TableWriteIter<'_>` (backed by `SpillRun::cursor_for_table` / `MergedWriteIter::for_table` in
  `crates/rizzdb-txn/src/txn/spill.rs`) that automatically filters `WriteOp::Cancelled` tombstones.
- Migrated every read, scan, index, facet, FTS, JSON-bitmap, FK, write, savepoint, DDL, and commit
  path across `rizzdb-txn` (`batch_stream.rs`, `facets.rs`, `index/read.rs`, `fts.rs`,
  `json_bitmap.rs`, `ordered.rs`, `txn/{mod,read,write,commit,ddl}.rs`) to `WriteOverlay`,
  including O(1)-RAM lockstep ascending-`RowId` merges in `BatchStream`, `scan_chunks`, and
  `scan_chunks_raw`, and fail-closed `has_table` guards in `scan_chunk`, `scan_range_batch`, and
  `scan_range_columns`.
- Added Pebble-style metamorphic spill-equivalence oracles (`write_set_spill_bytes = 256` vs
  `4 MiB`, both `RowStorage::Lsm` and `RowStorage::Column`, with positive proof of
  `txn-spill-*.tmp` creation):
  - `chunked_txn::write_overlay_metamorphic_spill_equivalence_all_access_paths` covering 24 `Txn`
    read/scan/index/facet/FTS/JSON-bitmap/`BatchStream` paths plus `SAVEPOINT` + `ROLLBACK TO
    SAVEPOINT` over spilled committed rows.
  - `spill_oracle_smoke::sql_write_set_spill_metamorphic_read_your_writes_and_fk_oracle` covering
    SQL read-your-writes and foreign-key `DELETE FROM parent` rejection over spilled child rows.
- Verification: `scripts/check-closeout.py --pre-push` passed all 18/18 steps (1,694 nextest,
  3,831 PG19, 433 ORM/psycopg).
- Friction / suggestions: none.

