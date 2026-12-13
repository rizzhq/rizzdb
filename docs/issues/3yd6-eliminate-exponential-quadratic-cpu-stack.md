---
id: ISS-3yd6
title: "Eliminate exponential/quadratic CPU, stack overflow, and unbudgeted OOM in vec_expr, regex, parser, LIKE, and query operators"
status: planned
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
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
