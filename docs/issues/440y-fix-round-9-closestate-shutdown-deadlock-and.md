---
id: ISS-440y
title: "Fix Round 9 CloseState shutdown deadlock and expr_eval TRIM/parse_pg_array/LIKE ESCAPE P0s"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-440y — Fix Round 9 CloseState shutdown deadlock and expr_eval TRIM/parse_pg_array/LIKE ESCAPE P0s

## Goal

Fix all 4 confirmed Round 9 P0 findings (1 in Domain 2, 3 in Domain 3) plus 2 defensive Domain 1 P2 file-length caps:
1. **3-way `CloseState::gate` shutdown deadlock** (`crates/rizzdb-txn/src/{close,retention,storage,checkpoint_capture,build,ddl,maintenance}.rs`): enforce the invariant that `TaskHandle::stop()` is never called while holding `CloseState::gate` (`CloseState::assert_not_held()`), eliminating all 5 in-gate `stop()` paths (`gc_task_step`, `checkpoint_step_inner`, `checkpoint`, `checkpoint_flushing`, and `build_step`).
2. **Uncancellable $O(N \cdot M)$ CPU hang in `LTRIM`/`RTRIM`/`BTRIM`** (`crates/rizzdb-query/src/sql/expr_eval.rs`): replace repeated linear `set.contains(ch)` scans with an $O(1)$-lookup deduplicated ASCII bitmask + `HashSet<char>` character filter, metered against `QueryMemoryPool` with cooperative cancellation polling.
3. **Unmetered memory amplification in `parse_pg_array` and scalar string functions** (`crates/rizzdb-query/src/sql/expr_eval.rs`): return a live `BudgetGuard` from `parse_pg_array` with per-element metering and cancellation polling; stream `JSON_BUILD_OBJECT`/`JSONB_BUILD_OBJECT` quoting with incremental budget + `MAX_SCALAR_STRING_BYTES` enforcement before allocation; eliminate the `Vec<char>` allocation in `SUBSTR`/`SUBSTRING` via direct `char_indices()` slicing; reserve `Vec<char>` / `.to_lowercase()` buffers in `PG_LIKE_ESCAPE`/`PG_ILIKE_ESCAPE`.
4. **Silent wrong results in `LIKE ... ESCAPE '%'` / `ILIKE ... ESCAPE '%'` (`like_match_escape`)** (`crates/rizzdb-query/src/sql/expr_eval.rs`): compile the escaped pattern into typed `LikeToken::{AnySeq, AnyChar, Literal(char)}` tokens so escaped `'%%'` is never misread as trailing `%` wildcards and dangling trailing escape characters are cleanly rejected (PostgreSQL SQLSTATE `22025`).
5. **Pre-read file-length caps** (`crates/rizzdb-txn/src/json_bitmap.rs`, `crates/rizzdb-log/src/recovery.rs`): bound `jbm-*.jbm` and `lost-*-*.report` file lengths before allocating read buffers during `Engine::open()`.

## Outcome

Fixed all 4 Round 9 confirmed P0 findings plus the 2 defensive pre-read file-length caps:

- **3-way `CloseState::gate` shutdown deadlock** (`crates/rizzdb-txn/src/{close,retention,storage,checkpoint_capture,build,ddl,maintenance}.rs`): added `CloseState::is_held_here()` and `CloseState::assert_not_held()` (enforced right before every `TaskHandle::stop()` in `remove_rep`, `remove_storage_task`, `end_dropped_build`, and `reap_dropped_tables`). Eliminated all in-gate `TaskHandle::stop()` paths across `gc_task_step`, `checkpoint_step_inner`, `checkpoint`, `checkpoint_flushing`, `maintain_storage`, `bulk_load` (nested checkpoint), and `build_step` (`BuildStepAction` releases `_gate` before `drop_index_with_failure` / `checkpoint_flushing` / `index_failed`).
- **`LTRIM`/`RTRIM`/`BTRIM` $O(N + M)$** (`crates/rizzdb-query/src/sql/expr_eval.rs`): replaced linear `set.contains(ch)` scans with a deduplicated 128-bit ASCII bitmask + `HashSet<char>` character filter metered against `QueryMemoryPool` with cooperative cancellation polling.
- **`parse_pg_array` & scalar string metering** (`crates/rizzdb-query/src/sql/expr_eval.rs`): updated `parse_pg_array` to return `(Vec<Option<String>>, BudgetGuard)` with per-element metering and cancellation polling; replaced `serde_json_quote` in `JSON_BUILD_OBJECT`/`JSONB_BUILD_OBJECT` with streaming `push_json_quoted_checked` / `push_scalar_str_checked` enforcing `QueryMemoryPool` and `MAX_SCALAR_STRING_BYTES` incrementally; rewrote `SUBSTR`/`SUBSTRING` to slice `&str` directly via `char_indices()` (zero `Vec<char>` allocation); reserved `Vec<char>` / `.to_lowercase()` buffers in `PG_LIKE_ESCAPE`/`PG_ILIKE_ESCAPE`.
- **`LIKE ... ESCAPE '%'` / `ILIKE ... ESCAPE '%'` correctness** (`crates/rizzdb-query/src/sql/expr_eval.rs`): compiled escaped patterns into typed `LikeToken::{AnySeq, AnyChar, Literal(char)}` tokens so escaped `'%%'` is never misread as trailing `%` wildcards and dangling trailing escape characters error cleanly.
- **Pre-read file-length caps** (`crates/rizzdb-txn/src/json_bitmap.rs`, `crates/rizzdb-log/src/recovery.rs`): capped `jbm-*.jbm` at 256 MiB (falling back to clean rebuild) and `lost-*-*.report` at 16 MiB (classifying oversized files as torn) before reading into memory.
- **Verification**: added `reap_dropped_tables_and_close_never_deadlock_under_background_workers` (`crates/rizzdb-txn/src/close_tests.rs`) and `round_nine_trim_array_json_budget_and_like_escape` across `Lsm` and `Column` storage (`crates/rizzdb-query/tests/fast/sql/expressions_cte.rs`); `scripts/check-closeout.py --pre-push` passed (1,544/1,544 tests, dynamically verifying `CloseState::assert_not_held()` workspace-wide).


