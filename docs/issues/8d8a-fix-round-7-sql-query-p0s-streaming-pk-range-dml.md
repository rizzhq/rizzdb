---
id: ISS-8d8a
title: "Fix Round 7 SQL/Query P0s: streaming PK range, DML/FK/facet scan metering & cancel, JSON dollar-key fusion, checkpoint reap deadlock"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-8d8a — Fix Round 7 SQL/Query P0s: streaming PK range, DML/FK/facet scan metering & cancel, JSON dollar-key fusion, checkpoint reap deadlock

## Goal

Fix all confirmed Round 7 P0 findings plus adjacent deadlock and P1 hardening:
1. Streaming, bounded, early-stopping PK range fast path (`crates/rizzdb-txn/src/txn/read.rs`, `crates/rizzdb-query/src/{reader,sql/mod}.rs`): replace eager `scan_range` in `try_exec_pk_range` and `PreparedSql::stream_query` with chunk-by-chunk `scan_range_chunks` honoring `LIMIT`/`OFFSET`, per-chunk `QueryMemoryPool` accounting, and cancellation/timeout polling (including streaming MVCC own-write merge).
2. Streaming, metered, cancellable DML, FK, and facet scans (`crates/rizzdb-txn/src/txn/{read,write}.rs`, `crates/rizzdb-query/src/{exec,operators,facets/bitmap_exec,sql/{mod,fk,json_pushdown}}.rs`): add `Txn::scan_chunks` for streaming FK child and keyless DML scans (with early stop on first match for `RESTRICT`/`NO ACTION`), chunk `txn.get_many` in `exec_update`/`exec_delete`, make `update_rows_where`/`delete_rows_where` predicates fallible (`Result<bool>`) for `check_cancel()`, meter `matching_row_ids`, `TopKOp`, `json_pushdown` candidate `RowId`s, and `FacetPath::Scan` `Counter::fold` against `QueryMemoryPool` with cancellation polling.
3. JSON `->` / `->>` literal `'$'` key fusion (`crates/rizzdb-sql/src/parser.rs`): exclude `p1 == "$"` and `p2 == "$"` in `fuse_json_step` so `doc -> '$' ->> 'a'` never collapses into `JSON_TEXT(doc, '$.a')` and silently strips `"$."`.
4. Deadlock & persistence hardening: eliminate the AB-BA deadlock between `capture_checkpoint -> reap_dropped_tables -> task.stop()` (holding `checkpoint_run`) and `storage_step_inner`'s panic-failover `checkpoint_step` (`crates/rizzdb-txn/src/{checkpoint_capture,storage}.rs`); support wide `Decimal` tag `10` (and `Bytes` tag `9`) in bitmap `.idx` decoder (`crates/rizzdb-index/src/file.rs`).

## Outcome

Fixed all Round 7 confirmed P0 findings plus the adjacent checkpoint panic-failover deadlock and bitmap `.idx` wide-Decimal decode gap:

- **Streaming, bounded PK range fast path** (`crates/rizzdb-txn/src/txn/read.rs`, `crates/rizzdb-query/src/{reader,sql/{mod,subquery,pg_catalog}}.rs`): added `Txn::scan_range_chunks` (with adaptive chunk sizing capped at 256 rows, `limit_hint` for `LIMIT`/`OFFSET` queries, and on-the-fly primary-key-ordered MVCC own-write merge) and `Reader::scan_range_chunks`. Rewrote `try_exec_pk_range` and `PreparedSql::stream_query` onto `try_stream_pk_range`, honoring `LIMIT`/`OFFSET` early-stop, `out_cols` projection, per-chunk `BudgetGuard` metering, and cooperative cancellation.
- **Streaming, metered, cancellable DML, FK, TopK, JSON pushdown, and facet scans** (`crates/rizzdb-txn/src/txn/{read,write}.rs`, `crates/rizzdb-query/src/{exec,operators,facets/bitmap_exec,sql/{mod,fk,json_pushdown}}.rs`): added `Txn::scan_chunks` for `fk::find_matching_children` (with early stop on first match for `RESTRICT`/`NO ACTION`) and `row_ids_matching_keyless`; chunked `txn.get_many` in `exec_update`/`exec_delete`; changed `Txn::update_rows_where`/`delete_rows_where` predicates to `Result<bool>` with per-row `check_cancel()`; metered `matching_row_ids`, `TopKOp`, `json_pushdown` candidate IDs, and `FacetPath::Scan` `Counter::fold` (`BTreeMap` growth + cancel polling) against `QueryMemoryPool`.
- **JSON literal `"$"` object key preservation** (`crates/rizzdb-sql/src/parser.rs`): excluded `p1 == "$"` and `p2 == "$"` from `fuse_json_step` so `doc -> '$' ->> 'a'` evaluates the literal `"$"` key instead of collapsing to `JSON_TEXT(doc, '$.a')`.
- **Checkpoint reap deadlock & bitmap `.idx` wide Decimal** (`crates/rizzdb-txn/src/{checkpoint_capture,storage}.rs`, `crates/rizzdb-index/src/file.rs`): moved `reap_dropped_tables()` before acquiring `checkpoint_run`, used non-blocking `try_lock` on `storage_step_inner`'s panic-failover checkpoint path, and added tags `9` (`Bytes`) and `10` (wide `Decimal`) to bitmap `.idx` `Body::value`.
- **Verification**: added permanent regression tests (`wide_decimal_and_bytes_bitmap_index_file_round_trips` in `crates/rizzdb-index/src/file_tests.rs`; `streaming_pk_range_dml_cancel_facet_budget_and_json_dollar_key` across both `Lsm` and `Column` storage in `crates/rizzdb-query/tests/fast/sql/expressions_cte.rs`); `scripts/check-closeout.py --pre-push` (1,541/1,541 tests) and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` all passed.


