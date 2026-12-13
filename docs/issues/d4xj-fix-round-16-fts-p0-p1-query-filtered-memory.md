---
id: ISS-d4xj
title: "Fix Round 16 FTS P0 & P1: query-filtered memory-bounded fts_scan_fallback and cap live FtsStore in-memory delta growth"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-d4xj — Fix Round 16 FTS P0 & P1: query-filtered memory-bounded fts_scan_fallback and cap live FtsStore in-memory delta growth

## Goal

Independent Red-Team Round 16 (Domain 2: Transactions, Concurrency & Indexes) identified 1 P0 and
1 P1 memory-bound defect in full-text search fallback and live delta retention:

1. **[P0] Unbounded per-query memory allocation in `Txn::fts_scan_fallback` and
   `Txn::fts_scan_fallback_u64` (`crates/rizzdb-txn/src/fts.rs`):**
   - Both fallback paths materialized a full in-memory `FtsIndex` (plus an unbounded
     `local_to_row: Vec<RowId>` in the u64 path) over every visible document in the table with no
     memory-budget check, defeating `scan_fallback` OOM protection on large corpora.
2. **[P1] Unbounded in-memory FTS delta growth under sustained concurrent writes
   (`persist_overflow` loop) or `Maintenance::Manual` (`crates/rizzdb-txn/src/fts.rs`):**
   - `FtsStore::apply_commit` unconditionally accumulated in-memory delta postings with no hard
     ceiling; when concurrent writes overflowed `persist_buffer`, `persist_one` discarded the
     persisted disk segment and kept the growing in-memory delta resident.

Fix both structurally:
- Add `FtsQueryFilter` and `FtsIndex::insert_doc_for_query_bounded` in
  `crates/rizzdb-index/src/fts/mod.rs` so fallback scans always compute exact corpus BM25
  statistics (`doc_count`, `total_doc_len`), index only terms matching the parsed query (exact,
  prefix, phrase, and 1-edit typo candidates) using sparse `doc_lengths` and zero `delta_docs`,
  and return `Error::MemoryBudgetExceeded` if retained fallback state exceeds `max_build_bytes`.
- Enforce `max_build_bytes` in `FtsStore::apply_commit` and `FtsStore::persist_one` (on
  `persist_overflow`), degrading cleanly to bounded `scan_fallback` and freeing resident delta
  memory instead of growing unboundedly.
- Add permanent Lsm+Column integration regression tests verifying query-filtered fallback search
  correctness, fallback `MemoryBudgetExceeded` enforcement, and `Maintenance::Manual` live delta
  capping.

## Outcome

Delivered as specified:
- Added `FtsQueryFilter` (`from_query`, `is_empty`, `matches_term`) and
  `FtsIndex::insert_doc_for_query_bounded` in `crates/rizzdb-index/src/fts/mod.rs` (plus sparse
  `doc_len` lookup when `doc_lengths` is empty), accumulating exact corpus BM25 stats while
  retaining postings and sparse doc lengths only for query-relevant terms (exact, prefix, phrase,
  and 1-edit typo candidates) under `max_bytes` (`Error::MemoryBudgetExceeded`).
- Updated `Txn::fts_scan_fallback` and `Txn::fts_scan_fallback_u64` in
  `crates/rizzdb-txn/src/fts.rs` to use query-filtered bounded insertion (early-returning on empty
  queries and budgeting `local_to_row` only for matching docs).
- Added `LiveFtsState::enter_scan_fallback` and `max_build_bytes` enforcement in
  `FtsStore::apply_commit` and `FtsStore::persist_one` (on `persist_overflow`), capping live delta
  RAM under `Maintenance::Manual` and breaking sustained write-storm `persist_overflow` loops.
- Added permanent unit test `query_filtered_bounded_insert_matches_full_index_bm25_and_caps_memory`
  (`0.012 s`) and `Lsm`+`Column` integration test
  `fts_manual_delta_cap_and_bounded_scan_fallback` (`0.751 s`).
- Verified locally with `cargo fmt --all --check`, `scripts/check-closeout.py --pre-push`, and
  `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`.
