---
id: ISS-3yd6
title: "Eliminate exponential/quadratic CPU, stack overflow, and unbudgeted OOM in vec_expr, regex, parser, LIKE, and query operators"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-3yd6 — Eliminate exponential/quadratic CPU, stack overflow, and unbudgeted OOM in vec_expr, regex, parser, LIKE, and query operators

## Goal

Eliminate all Round 1 independent Red-Team CPU/stack/memory DoS findings across SQL compilation,
parsing, pattern matching, and query operators:

1. **Linear-time `vec_expr::compile_expr_hint`:** Distinguish `NeedsNullHint` from `Unsupported`
   so unsupported subtrees never trigger $2^N$ re-compilation hangs.
2. **Bounded regex compilation (`regex.rs`):** Fold repeats over empty subexpressions, enforce a
   hard compile-step cap, and poll `budget::check_cancel()`.
3. **Global column ceiling (`MAX_COLUMNS`) & fallible wire/binder conversions:** Prevent $2^N$
   column OOM via chained `WITH` CTEs + `SELECT *` and replace `i16`/`u16` `.expect()` panics.
4. **Cumulative AST height bound & iterative `Drop`:** Cap cumulative expression height across
   nested left-deep operator chains and implement iterative `Drop` for `SqlExpr` / `BoundExpr`.
5. **Linear-time `LIKE` matching (`like.rs`):** Replace quadratic `find_bytes` and backtracking
   `LikePattern::Tokens` with linear-time `memmem`/DP matching.
6. **Complete `QueryMemoryPool` metering & cancellation:** Incrementally meter `CONCAT_WS`,
   `PG_ARRAY`, `exec_select_no_from`, `GENERATE_SERIES`, `UNION [ALL]` (single hash table), and
   `try_exec_correlated`; poll `check_cancel()` in `TopKOp` and `FilterProjectOp`.

## Outcome

All six Red-Team Round 1 CPU, stack, and memory DoS classes are eliminated structurally:

- **Linear-time `vec_expr` compilation (`crates/rizzdb-query/src/sql/vec_expr.rs`):** Separated
  `CompileSkip::NeedsNullHint` from `CompileSkip::Unsupported` and cached already-compiled `CASE`
  arms so unsupported subtrees never trigger $2^N$ re-compilation hangs.
- **Bounded regex compilation (`crates/rizzdb-query/src/sql/regex.rs`):** Added bottom-up empty
  folding in `Parser` (`fold_seq`, `fold_frame`, `push_repeat`), a hard `MAX_COMPILE_STEPS = 65_536`
  compile step limit, and periodic `budget::check_cancel()` polling during NFA emission.
- **Global `MAX_COLUMNS = 1_600` & fallible wire/binder conversions (`crates/rizzdb-sql`,
  `crates/rizzdb-query`, `crates/rizzdb-server/src/wire.rs`):** Enforced `MAX_COLUMNS` across
  `describe_select`, `binder::col_id_from_usize`, `VirtualReader::register`, and
  `select_output_column_names`; replaced `i16`/`i32` `.expect()` panics in `wire.rs` with fallible
  protocol errors.
- **Exact AST height bound (`crates/rizzdb-sql/src/parser.rs`):** Tracked exact constructed subtree
  height (`Parser::last_height <= MAX_TREE_DEPTH = 257`) across every primary, unary, comparison,
  balanced `AND`/`OR`, and left-deep arithmetic/concat/postfix chain so deeply nested chains are
  rejected at parse time without overflowing the call stack during walking or dropping.
- **Linear-time `LIKE` matching (`crates/rizzdb-core/src/like.rs`, `expr_eval.rs`):** Added
  Crochemore-Perrin Two-Way $O(N+M)$ substring search to `find_bytes`, replaced backtracking
  `LikePattern::Tokens` with segment-based matching, and wired cooperative cancellation via
  `matches_with_cancel`.
- **Metered operators & cooperative cancellation (`operators.rs`, `expr_eval.rs`, `subquery.rs`):**
  Incrementally reserved bytes in `QueryMemoryPool` across `CONCAT_WS`, `PG_ARRAY`,
  `exec_select_no_from`, `GENERATE_SERIES`, `exec_union_in_virtual` (with single-table $O(N)$
  `UNION` deduplication), and `try_exec_correlated`, and added per-batch `check_cancel()` in
  `FilterProjectOp` and `TopKOp`.

Verified via `rizzdb-core::like::tests::adversarial_like_patterns_finish_in_linear_time`,
`rizzdb-query::fast::sql::expressions_cte::dos_bounds_vec_expr_regex_cte_ast_like_and_memory`,
`scripts/check-closeout.py --pre-push`, and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`.

