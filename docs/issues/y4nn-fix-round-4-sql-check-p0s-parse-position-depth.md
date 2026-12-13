---
id: ISS-y4nn
title: "Fix Round 4 SQL & CHECK P0s: parse_position depth, DenseSeen i64::MAX, agg/join memory budgets, CHECK RENAME/DROP"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-y4nn — Fix Round 4 SQL & CHECK P0s: parse_position depth, DenseSeen i64::MAX, agg/join memory budgets, CHECK RENAME/DROP

## Goal

Fix all confirmed Round 4 SQL, Executor, and `CHECK` Evolution P0/P1 findings:
1. `parse_position` stack overflow bypassing `MAX_EXPR_DEPTH` (audit all parser recursive entry points for `enter_depth`).
2. `DenseSeen::try_expand` out-of-bounds panic near `i64::MAX` due to `u64::saturating_add` off-by-one on `old_end`.
3. Unbounded memory DoS bypassing `QueryMemoryPool` in `finish_agg_rows`, `sort_keys` (`exec_scan_with_exprs`, `exec_scan_with_json_pushdown`), and `fts_pushdown` Top-K `out_rows` (plus cooperative cancellation in `finish_agg_rows`).
4. Unbounded memory DoS bypassing `QueryMemoryPool` & `join_memory_budget` in `stream_join::probe_batch` (bound probe output in chunks with budget & cancellation checks).
5. `ALTER TABLE RENAME COLUMN` / `DROP COLUMN` failing to rewrite or corrupting `CHECK` constraints with unquoted keyword column names (`key`, `date`, `text`, etc.) or 3-part JSON dot-paths (`t.doc.status`, `t.t.a`) — replace heuristic with chain-aware token resolution and post-evolve `CHECK` re-validation.
6. P1 silent wrong results: `ILIKE ... ESCAPE '<uppercase>'` / multi-char escape, `vec_expr.rs` ambiguous `ORDER BY` alias, and `compile_on_conflict` skipping `IndexFailed` unique indexes.

## Outcome

Fixed all confirmed Round 4 SQL, Executor, and `CHECK` Evolution P0/P1 findings:
1. Enforced `MAX_EXPR_DEPTH` in `Parser::parse_position` (`crates/rizzdb-sql/src/parser.rs`), preventing stack overflow on nested `POSITION(... IN ...)` expressions.
2. Switched `DenseSeen::try_expand` (`crates/rizzdb-query/src/distinct.rs`) to `u128` span arithmetic so `old_end` never saturates near `i64::MAX`.
3. Added `QueryMemoryPool` charging (and cooperative cancellation) for `out_rows` and `sort_keys` in `finish_agg_rows`, `exec_scan_with_exprs`, `exec_scan_with_json_pushdown` (`crates/rizzdb-query/src/sql/expr_eval.rs`), and the FTS top-K path (`crates/rizzdb-query/src/sql/fts_pushdown.rs`).
4. Replaced unbounded probe-batch materialization in `stream_join` (`crates/rizzdb-query/src/join/stream.rs`) with bounded 4,096-pair chunking (`BuildTable::probe_chunked`) and per-chunk `BudgetGuard` reservations against `QueryMemoryPool`.
5. Replaced the brittle keyword/dot heuristic in `crates/rizzdb-core/src/schema.rs::check_column_token_spans` with chain-aware dot-path resolution (`live_cols` + `CheckTokKind::StringLit` + context-aware reserved keyword filtering) and added pre-commit `validate_table_checks` on both autocommit and transactional `ALTER TABLE RENAME COLUMN` (`crates/rizzdb-query/src/sql/mod.rs`).
6. Fixed `PG_ILIKE_ESCAPE` / `PG_LIKE_ESCAPE` (`expr_eval.rs`) to lowercase the escape char for `ILIKE` and reject multi-char escape strings, fixed `build_direct_agg_projection` (`vec_expr.rs`) to decline ambiguous duplicate `ORDER BY` aliases, and switched `compile_on_conflict` (`sql/mod.rs`) to `txn.active_unique_indexes_of`.
- Added regression test `sql_position_depth_dense_distinct_budget_stream_join_check_rename_and_ilike` in `crates/rizzdb-query/tests/fast/sql/expressions_cte.rs`.
- Verified with `scripts/check-closeout.py --pre-push` (1,530/1,530 tests passed) and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`.


