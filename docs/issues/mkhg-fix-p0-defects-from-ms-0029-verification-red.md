---
id: ISS-mkhg
title: "Fix P0 defects from MS-0029 verification Red-Team audit"
status: done
priority: P0
milestone: MS-0029
depends: []
created: 2026-12-14
closed: 2026-12-14
---

# ISS-mkhg — Fix P0 defects from MS-0029 verification Red-Team audit

## Goal

Remediate all 16 confirmed P0 defects (plus 2 adjacent P1 defects) identified by the fresh blind
4-domain Red-Team verification audit on `362aaa8` (`MS-0029` exit criterion 4):

- **Domain 1 (Storage & Sidecars):**
  - Meter shredded-JSON subcolumn + residual decode incrementally inside `JsonShredded` `decode_range`/`gather` and eliminate double-counting in `reconstruct_shredded_at`.
  - Chunk `fts_exec_snapshot`, `json_bitmap_eval`, and `json_bitmap_facet_counts` `multi_get` lookups into bounded pages with cooperative cancellation and byte-budget checks.
  - Meter facet top-K heap push/evict (`sort_rows.rs`), chunk large candidate fetches in `page_of_candidates_by_columns` and `FacetPath::Fetch`, and meter `ordered_ranges` sequence buffers incrementally.
  - Propagate cooperative cancellation (`check_query_cancel`) through FTS typo collection, phrase filtering, WAND top-K scoring, and scan fallbacks.
- **Domain 2 (Txn, Fence & Server):**
  - Wrap both Simple and Extended Query `COPY FROM STDIN` in `with_query_control_hook` and `QueryMemoryPool::run`, and meter `CopyRecordParser` unescape scratch buffers.
  - Re-check `self.disconnected()` inside the queue lock in `Subscription::push` to prevent a drop/push race from retaining events after unsubscribe.
- **Domain 3 (SQL IR & Semantics):**
  - Preserve original `SqlExpr` on bind errors and skip non-coercion-candidate expressions in `coerce_select_branches_in_meta` so `HAVING` aliases and ambiguous columns behave correctly instead of rewriting to `NULL`.
  - Cap array cast nesting depth (`<= 6`) and charge parser node budget in `parser.rs`.
  - Clear already-materialized CTE definitions before binding the outer `SELECT` in `decorrelate.rs` so CTEs shadowing base tables do not re-bind against themselves.
  - Preserve untyped `NULL` (`Unknown`) across `UNION` arms during branch coercion and `describe_select_opt`.
  - Thread `enclosing_ctes` through correlated subquery scope analysis, substitution, outer-ref collection, and aggregate validation.
  - Push inner `BindScope` and `outer_ref_stack` frames before CTEs/FROM/JOINs in `SqlBinder::bind_select` so correlated `TableFunc` args, CTEs, and `JOIN ON` bind outer refs cleanly.
- **Domain 4 (Optimizer & Bounds):**
  - Prefix normalized JSON bitmap paths with `"$."` in `eval_jbm` so literal `$` keys (`$.$.brand`) are not double-stripped.
  - Guard `JsonSubcolPlan` candidate memory with `BudgetGuard` and pre-check `remaining_bytes()` so streaming fallback does not latch `Meter::exceeded`.
  - Add `ExecCtx::enter` (pointer-equality fast path) in `run_with_ctx` / `execute_traced_with_ctx` and guard finished `Meter` instances against post-release charges and leaks.
  - Scope `TopKOp`'s per-batch temporary `may` vector to a per-batch `BudgetGuard`.
  - Meter/bound `try_stream_pk_in_list` keys and upfront `select_by_tie_keys` allocations.

## Outcome

Fixed all 16 P0 defects and 2 adjacent P1 defects across `rizzdb-lsm`, `rizzdb-index`, `rizzdb-txn`,
`rizzdb-sql`, `rizzdb-query`, `rizzdb-server`, and `rizzdb-sync`, and added targeted regression
tests (`verification_audit_sql_ir_bitmap_and_cancel_regressions` in `crates/rizzdb-query/tests/fast/sql/fts.rs`
and `exec_ctx_enter_binds_thread_locals_and_guard_drop_prevents_pool_leak` in `crates/rizzdb-query/src/budget.rs`).
All pre-push checks (`scripts/check-closeout.py --pre-push`) passed.

