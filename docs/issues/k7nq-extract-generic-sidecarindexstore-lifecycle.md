---
id: ISS-k7nq
title: "Extract generic SidecarIndexStore lifecycle unifying FtsStore and JsonBitmapStore"
status: planned
priority: P1
milestone: MS-0029
depends: []
created: 2026-12-13
---

# ISS-k7nq — Extract generic SidecarIndexStore lifecycle unifying FtsStore and JsonBitmapStore

## Goal

`crates/rizzdb-txn/src/fts.rs` (2,302 LOC, 6 commits in `MS-0028`) and
`crates/rizzdb-txn/src/json_bitmap.rs` (1,578 LOC, 7 commits in `MS-0028`) hand-duplicate the
same delicate concurrency state machine: `persist_lock` + atomic `apply_commit` against torn
reads, budgeted `build_buffer` during online `CREATE INDEX`, `persist_buffer` + rebase +
overflow fallback during streaming disk persistence, `scan_fallback` on memory budget exhaustion
or corruption, and `CloseState`/checkpoint/transactional-DDL coordination. Mirror-image P0 bugs
repeatedly surfaced in both stores across Rounds 1–15.

Extract a single generic `SidecarIndexStore<I: SidecarIndex>` lifecycle state machine
(`Building -> Live -> Persisting -> Fallback -> Closed`):

- Centralize locking, atomic `apply_commit`, budgeted `build_buffer`/`persist_buffer` with rebase
  and overflow handling, `scan_fallback`, `checkpoint_volume_due` accounting, and
  `CloseState`/DDL hooks in one module (inspired by
  `refs/duckdb/src/storage/table/table_index_list.cpp` and
  `refs/tantivy/src/indexer/segment_updater.rs`).
- Migrate both `FtsStore` and `JsonBitmapStore` to implement the narrow `SidecarIndex` trait
  (domain apply, streaming write, byte estimation, query).
- Verify the generic state machine with `loom`/`shuttle` concurrency models and document the
  contract (plus the trade-off vs. per-run ClickHouse-style
  `refs/clickhouse/src/Storages/MergeTree/MergeTreeIndices.h` indexes) in an ADR.
