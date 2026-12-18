---
id: ISS-tfnm
title: "MS-0041 closeout: fix scan and point-read regressions and update spill memory-limit test"
status: done
priority: P1
milestone: MS-0041
depends: []
created: 2026-12-18
closed: 2026-12-18
---

# ISS-tfnm — MS-0041 closeout: fix scan and point-read regressions and update spill memory-limit test

## Goal

Resolve the performance regressions, unordered secondary-index emission-order change, and nightly
query-memory-limit test failure surfaced during the `MS-0041` closeout gate (5-round release A/B
`scripts/bench-smoke.py` vs baseline `040bf83` and hosted `nightly.yml` run `50383336667`):

1. `sql/sql_olap_group_by` regressed +11.6% wall clock (+15.8% callgrind instructions) because
   `LsmColumnScan::entries_run` called `appended_bytes` across all output columns on every row.
2. `sql/sql_join_pk_lookup` changed emission order (`RowId` -> index key order) and regressed
   +10.3% because `Storage::index_ranges` routed secondary ordered indexes through chunked
   `OrderedOrder` instead of `RowCursor`, and `decode_prefix_block_sorted` searched each block
   from index 0 instead of reusing a monotonic `search_from` hint.
3. `oltp/2a`, `oltp/2b`, `oltp/4a`, and `oltp/4b` regressed +10.0% to +12.4% because
   `KeyLogRoot::probe_prefix` checked key length and timestamp before the 8-byte prefix head,
   `CatalogSnapshot::table` was not inlined, and `Txn::insert` / `update` / `update_columns`
   cloned `TableDef` on every write even when no value exceeded `inline_value_threshold`.
4. `facade_and_server::slow_read_queries_fail_past_the_query_memory_limit` failed in `nightly.yml`
   (`full`, `lsm-tiny`, `storage-column`) because `GROUP BY id` and `COUNT(DISTINCT s)` now
   complete by spilling under `ADR-0080` when their final output fits within the 2 MiB budget.

## Outcome

- **Columnar scan chunk accounting (`crates/rizzdb-log/src/codec.rs`, `crates/rizzdb-lsm/src/colscan/entries.rs`):**
  `push_walked_value` and `append_walked_row_slots_with_blobs` now return total materialized
  out-of-row blob bytes (`0` for inline values), eliminating per-row `appended_bytes` scans in
  `LsmColumnScan::entries_run`.
- **Secondary ordered-index scans & batch prefix probes (`crates/rizzdb-txn/src/ordered.rs`, `crates/rizzdb-exec/src/storage.rs`, `crates/rizzdb-lsm/src/run/fetch.rs`):**
  Added `Txn::is_primary_key_index`, removed per-chunk `TableDef::clone` in
  `index_range_chunk_columns`, restricted `OrderedOrder` in `Storage::index_ranges` to
  primary-key index scans so secondary ordered indexes use single-pass `RowCursor` (`RowId`
  order), and added a monotonic `search_from` hint to `RunHandle::decode_prefix_block_sorted`.
- **Point-read and DML write hot paths (`crates/rizzdb-lsm/src/keylog.rs`, `crates/rizzdb-txn/src/catalog.rs`, `crates/rizzdb-txn/src/txn/mod.rs`, `crates/rizzdb-txn/src/txn/write.rs`):**
  Hoisted the 8-byte prefix head check first in `KeyLogRoot::probe_prefix`, marked
  `CatalogSnapshot::table` `#[inline]`, and added a zero-clone `Txn::externalize_row_for` fast
  path skipping `TableDef::clone` when no value exceeds `inline_value_threshold`.
- **Nightly test (`crates/rizzdb/tests/suite/facade_and_server.rs`):**
  Updated `slow_read_queries_fail_past_the_query_memory_limit` to assert that unspillable
  oversized result materializations (`SELECT id, s, COUNT(*) FROM t GROUP BY id, s`,
  `SELECT id, s FROM t`, `ORDER BY`, `DISTINCT id, s`) still fail with `MemoryBudgetExceeded`,
  while spillable `GROUP BY id` and `COUNT(DISTINCT s)` complete by spilling and release pool
  memory (`pool.used() == 0`).
- **Verification:** 5-round interleaved release A/B vs baseline `040bf83` (with 5-round A/A noise
  calibration) passed with zero plan/row-digest changes and zero regressions (`oltp/2a` +3.6%,
  `oltp/2b` +5.0%, `oltp/4a` +7.3%, `oltp/4b` +1.1%, `sql_join_pk_lookup` -0.4%,
  `sql_olap_group_by` +1.5%, `eshop/Q1-Q3` -1.6% to -6.6%); callgrind confirmed sub-ms PK
  queries have zero instruction regressions (`sql_pk_point` -0.2%, `sql_pk_in_50` +1.1%,
  `sql_pk_range_100` +2.6%). `slow_read_queries_fail_past_the_query_memory_limit`,
  `scripts/check-closeout.py --pre-push`, and `cargo doc --workspace --no-deps --all-features`
  all passed.

