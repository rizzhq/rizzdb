---
id: ISS-5bhz
title: "Fix Round 10 P0s: row_id_by_unique_index fallback, JsonBitmap Float64 Int64 range, StoredStatement QueryMemoryPool & AST metering"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-5bhz — Fix Round 10 P0s: row_id_by_unique_index fallback, JsonBitmap Float64 Int64 range, StoredStatement QueryMemoryPool & AST metering

## Goal

Fix all 3 unique Round 10 confirmed P0 findings plus 3 adjacent Round 10 P2 cleanups:
1. **Snapshot isolation in `Txn::row_id_by_unique_index`** (`crates/rizzdb-txn/src/txn/read.rs`): fall through to the snapshot scan on `Err(Error::UnknownIndex { .. })` (matching `assert_unique_index_exists`) instead of returning false `Ok(None)` after a concurrent `DROP INDEX` or `TRUNCATE TABLE`.
2. **Large `Int64` vs `Float64` false negatives in `JsonBitmapIndex::match_values`** (`crates/rizzdb-index/src/json_bitmap.rs`): range-scan all indexed `Value::Int64(n)` keys whose IEEE-754 `n as f64 == fv` for `|fv| >= 2^53` (including `fv == 2^63` covering `i64::MAX`), restoring exact parity with `match_json_values_row` and `match_range`.
3. **Prepared-statement global `QueryMemoryPool` reservation & full recursive AST metering** (`crates/rizzdb-query/src/sql/mod.rs`, `crates/rizzdb-server/src/protocol.rs`): walk all `Statement`/`SelectStmt`/`SqlExpr` variants (including `unions`, `ctes`, `joins`, subqueries, `Explain`, `Delete`, `InsertSource::Select`, `CreateTable`) in `PreparedSql::estimated_ast_bytes()` and attach a live `MemoryReservation` from `QueryMemoryPool` to `StoredStatement` (resized on replace / cached `Describe`, released on close/disconnect).
4. **Adjacent P2 hygiene**: enforce `MAX_COLUMNS` on `VALUES` tuples and reject duplicate `LIMIT`/`OFFSET` clauses (`crates/rizzdb-sql/src/parser.rs`), align `sql_cmp_mixed` with `canonical_dec_to_f64` (`crates/rizzdb-core/src/types.rs`), and cap inline `unique_indexes.len() <= u16::MAX` in `create_table_with_options` / staged `CreateTableWithIndexes` (`crates/rizzdb-txn/src/{ddl,txn/ddl}.rs`).

## Outcome

- **Snapshot isolation in `Txn::row_id_by_unique_index`** (`crates/rizzdb-txn/src/txn/read.rs`): falls through to the snapshot scan on `Err(Error::UnknownIndex { .. })`, matching `assert_unique_index_exists`, so concurrent `DROP INDEX` or `TRUNCATE TABLE` never causes a pre-existing snapshot to return false `Ok(None)`. Verified across `Reference`, `Lsm`, and `Column` storage in `row_id_by_unique_index_preserves_snapshot_after_concurrent_drop_and_truncate`.
- **`JsonBitmapIndex::match_values` `Float64`-vs-`Int64` parity** (`crates/rizzdb-index/src/json_bitmap.rs`): brackets `pb.values.range(Value::Int64(lo)..=Value::Int64(hi))` with `next_down()`/`next_up()` for `|fv| >= 2^53` (including `fv == 2^63` covering `i64::MAX`) and compares `Value::float(*iv as f64) == *v`, matching `coerce_shredded_scalar` and `match_range` across all boundaries (`match_values_float64_matches_large_int64_keys_above_2_pow_53`).
- **Prepared-statement global `QueryMemoryPool` reservation & recursive AST metering** (`crates/rizzdb-query/src/sql/mod.rs`, `crates/rizzdb-server/src/protocol.rs`): implemented full recursive `estimate_stmt_bytes` / `estimate_select_bytes` / `estimate_table_ref_bytes` / `estimate_select_item_bytes` / `estimate_expr_bytes` wired into `PreparedSql::estimated_ast_bytes()`; attached a live `QueryMemoryPool` `MemoryReservation` to `StoredStatement`, resized on replace and `cached_desc` updates (skipping cache if global pool resize fails) and released on close/DEALLOCATE/disconnect. Verified in `pgwire_prepared_statements_share_global_query_memory_pool_and_meter_select_ast` and updated `pgwire_extended_query_25p02_across_parse_bind_describe_and_portal_memory_cleanup`.
- **Adjacent P2 hygiene**: rejected duplicate `LIMIT`/`OFFSET` clauses and `VALUES` tuples wider than `MAX_COLUMNS` (`crates/rizzdb-sql/src/parser.rs`), aligned `sql_cmp_mixed` with `canonical_dec_to_f64` (`crates/rizzdb-core/src/types.rs`), and capped inline `unique_indexes.len() <= u16::MAX` (`crates/rizzdb-txn/src/{ddl,txn/ddl}.rs`).
- **Verification**: `scripts/check-closeout.py --pre-push` (1547/1547 nextest ci tests, fmt, clippy, xtask check-disallowed, records check) and `cargo doc --workspace --no-deps` passed with zero warnings.
- **ADR**: none (bug fixes and completion of existing `QueryMemoryPool` enforcement; no new format, API, or architectural contract).
- **Friction / suggestions**: none.


