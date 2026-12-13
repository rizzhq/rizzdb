---
id: ISS-jh67
title: "Fix Round 5 COPY bulk_load key-buffer OOM and portal/parser AST memory bounds"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-jh67 — Fix Round 5 COPY bulk_load key-buffer OOM and portal/parser AST memory bounds

## Goal

Fix all confirmed Round 5 Server, `COPY` bulk-load, and SQL parser memory-bound P0 findings (plus adjacent P1 hardening):
1. Unbounded primary-key RAM accumulation in `LsmAuthority::bulk_load_write` during `COPY ... FROM STDIN` direct bulk load (`crates/rizzdb-txn/src/lsm/durable.rs`, `bulk_load.rs`, `copy.rs`): bound key buffering with incremental ascending flushes and disk-backed sorted key-run spilling + bounded-fan-in k-way merge duplicate detection (`<= 16` open spill files), honor `QueryMemoryPool` limits from `COPY`, and propagate cooperative cancellation/timeout checks into key sort/merge.
2. Unbounded AST amplification and detached `BoundStatement` portal retention (`crates/rizzdb-sql/src/parser.rs`, `crates/rizzdb-query/src/sql/mod.rs`, `crates/rizzdb-server/src/protocol.rs`): count `InsertValue::Default`/`DecimalText`, `INSERT` rows, and `UPDATE` assignments against `MAX_AST_NODES`, compute accurate AST footprint estimates on `PreparedSql`, include `BoundStatement` bytes in `StoredPortal::params_bytes` and `QueryMemoryPool` so `Close('S')` cannot shed portal AST accounting, and meter `prepare_sql` in `execute_simple_statement` under `QueryMemoryPool`.
3. P1 hardening: reject non-`SELECT` statements in `Connection::query` / `Connection::query_prepared` before executing/committing mutations, and ensure `COPY` always runs `drain_until_done` after `CopyInResponse` even if `session.begin()` fails.

## Outcome

Fixed all confirmed Round 5 Server, `COPY` bulk-load, and SQL parser memory-bound P0 findings (plus adjacent P1 hardening):
- **Bounded external-merge primary-key sorting for `bulk_load` & `COPY ... FROM STDIN` (`crates/rizzdb-txn/src/lsm/durable.rs`, `table.rs`, `bulk_load.rs`, `crates/rizzdb-server/src/copy.rs`):** Replaced the unbounded `keys: Vec<(Key, u64)>` accumulator in `LsmAuthority::bulk_load_write` with `BulkKeySorter`, which bounds in-memory key buffering to `max_key_buf_bytes` (default 16 MiB), spills sorted temporary `Tree::Keys` runs to disk with adaptive fan-in compaction (`<= 16` open spill files, shrinking fan-in down to 2 for megabyte-scale keys) and immediate retirement of superseded intermediate spill runs, performs duplicate-key detection across all spill chunks, retires all remaining spill files via a dedicated `BulkFileGuard` on exit, and polls cooperative cancellation/timeout hooks during spilling and k-way merging. `copy.rs` reserves the key buffer ceiling under `QueryMemoryPool` and routes through `EngineInner::bulk_load_try_with_mode_bounded`, and handles `session.begin()` errors without bypassing `wire_iter.drain_until_done()`.
- **`MAX_AST_NODES` completeness & portal/Simple-Query AST metering (`crates/rizzdb-sql/src/parser.rs`, `crates/rizzdb-query/src/sql/mod.rs`, `crates/rizzdb-server/src/protocol.rs`):** Counted `INSERT` rows, `InsertValue::Default`/`DecimalText`, `UPDATE`/`ON CONFLICT DO UPDATE` assignments, and `SqlUpdateExpr::Default`/`DecimalLiteral` against `MAX_AST_NODES`; added `PreparedSql::estimated_ast_bytes()` and used it in `handle_parse`; added `StoredStatement::approx_bytes` into `StoredPortal::params_bytes` and `QueryMemoryPool::reserve` in `handle_bind` so `Close('S')` cannot shed AST memory accounting while portals retain `BoundStatement`; and metered Simple Query `prepare_sql` + AST bytes under `QueryMemoryPool` in `execute_simple_statement`.
- **Safe `Connection::query` pre-check (`crates/rizzdb-query/src/sql/mod.rs`, `crates/rizzdb/src/lib.rs`):** Added `PreparedSql::returns_rows()` and verified it before executing in `Connection::query` and `Connection::query_prepared` so non-row-returning DML/DDL statements cannot execute and commit before returning `InvalidQuery`.
- **Verification:** Added `bulk_load_external_key_spill_merge_and_duplicate_detection` and `pgwire_round5_copy_key_spill_and_portal_ast_bounds` across `row` and `column` storage; `scripts/check-closeout.py --pre-push` (1,535/1,535 passed) and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` passed cleanly.


