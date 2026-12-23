---
id: ADR-0102
title: "Unified transaction write overlay for spilled read-your-writes"
status: accepted
created: 2026-12-23
issues: [ISS-919z]
---

# ADR-0102 — Unified transaction write overlay for spilled read-your-writes

## Context

Under `ADR-0081`, a large transaction spills its in-memory `writes: BTreeMap<(TableId, RowId), WriteOp>`
into private disk-backed `SpilledWriteSet` runs and clears the in-memory map. Because `writes` and
`spilled` were exposed as separate `pub(crate)` fields on `TxnMutableState`, newer and streaming
read paths (`BatchStream::over`, `scan_chunk`, `scan_chunks`, `scan_chunks_raw`,
`scan_range_chunks`, `scan_range_batch`, `scan_range_columns`, `facets::own_rows*`,
`index::read::fetch_rows_columns`, `bitmap_candidates`, `own_matches`, `lookup_by_scan`, and
`facets_by_scan`) read `self.state.writes` directly and silently ignored `self.state.spilled`. That
broke read-your-writes on SQL table scans and let foreign-key `DELETE FROM parent` checks
(`matching_children` via `scan_chunks`) miss spilled child rows and commit orphaned children.

Reference designs prevent this class of bug structurally rather than by discipline:
- FoundationDB (`refs/foundationdb/fdbclient/include/fdbclient/ReadYourWrites.h`, `RYWIterator.cpp`)
  encapsulates the underlying transaction and funnels every read through one overlay view.
- Pebble (`refs/pebble/db.go`, `get.go`, `batch.go`) routes point gets and iterators through a
  single `Reader` + merging iterator over committed data and uncommitted batches.
- RocksDB (`refs/rocksdb/utilities/transactions/write_unprepared_txn.cc`) tracks spilled sequence
  ranges in `unprep_seqs_` and gates every read surface through one callback/overlay.

## Decision

1. **Encapsulated `WriteOverlay`:** Move `writes` and `spilled` into a dedicated `WriteOverlay`
   struct (`crates/rizzdb-txn/src/txn/overlay.rs`) whose backing fields are strictly private to that
   module. No read path outside `overlay.rs` may access `writes` directly.
2. **Single unified read API (`TableWriteIter`, `get`, `contains`, `has_table`):** Every read,
   scan, index lookup, facet query, and FK check reads uncommitted state exclusively through
   `WriteOverlay`:
   - `has_table(t)` checks both in-memory writes and spilled run table sets.
   - `get(t, id)` and `contains(t, id)` check in-memory writes first, then spilled runs
     (newest-write-wins).
   - `table_iter(t)` returns a streaming peekable `TableWriteIter<'_>` yielding `(RowId, Cow<'_, WriteOp>)`
     in strict ascending `RowId` order — zero-copy (`Cow::Borrowed`) when the table has no spilled
     runs, and k-way merged (`Cow::Owned`) over spilled runs + in-memory writes when spilled.
3. **Bounded streaming scans:** `BatchStream`, `scan_chunks`, and `scan_chunks_raw` merge the
   storage cursor with `TableWriteIter<'_>` in lockstep ascending `RowId` order without
   materializing spilled write sets into RAM.
4. **Explicit unspilled-only boundary:** Mutation, savepoint, non-spilled commit, and DDL paths
   that require unspilled writes go through explicitly named `WriteOverlay` methods (such as
   `unspilled_writes()`, which asserts `!is_spilled()`).
5. **Metamorphic verification:** A Pebble-style metamorphic oracle executes identical randomized
   transactional histories (point reads, SQL scans, secondary/bitmap/JSON/FTS indexes, facets,
   savepoints, rollbacks, and FK parent/child DML) under `write_set_spill_bytes = 256` versus
   `4 MiB` and asserts identical outputs and referential integrity.

## Consequences

- Forgetting `self.state.spilled` in any new or existing read path becomes a compile-time error.
- Unspilled transactions keep zero-copy `BTreeMap` iteration on the hot path.
- Spilled transactions preserve exact read-your-writes and foreign-key integrity across every scan
  and index path in bounded memory.
