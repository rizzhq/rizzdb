---
id: IS-mr59
title: "Fix window/named-window stack overflow, TableFunc subquery rebinding, RANGE NULL bounds, and spill P1s"
status: done
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-mr59 — Fix window/named-window stack overflow, TableFunc subquery rebinding, RANGE NULL bounds, and spill P1s

## Goal

Close all 5 P0 and 4 P1 findings surfaced by the Round 2 independent blind BARS re-audit across
`sql` and `exec-subq`:

1. **`sql` (2 P0):**
   - Guard `parse_window_frame_bound` (`crates/rizzdb-sql/src/parser.rs`) with `enter_depth()`
     around `parse_concat()` so nested window frame bounds cannot bypass `Limit::ExprDepth` and
     overflow the stack.
   - Add `Limit::Windows` (max 64) + `bump_nodes(1)` in `parse_window_clause` and enforce a depth
     cap with $O(1)$ `HashSet` cycle detection in `SqlBinder::resolve_named_window`
     (`crates/rizzdb-sql/src/ir.rs`).
2. **`exec-subq` (3 P0, 4 P1):**
   - Visit `BoundFrom::TableFunc::args` in `for_each_expr` / `for_each_expr_mut`
     (`crates/rizzdb-exec/src/subquery/cte.rs`) so `max_param`, `bind_outer`,
     `split_aggregate::rebind_subquery`, and `shift_outer` all handle correlated table-function
     arguments without parameter collisions or stale slot indices.
   - Return `non_null.hi` in `range_lower_bound` and `non_null.lo - 1` in `range_upper_bound`
     (`crates/rizzdb-exec/src/window/frame.rs`) so `UNBOUNDED` + offset `RANGE` frames preserve
     trailing/leading `NULL`s.
   - Validate `WindowFrameBound::Preceding(e)` per row in `eval_spilled_last_value_current`, and
     guard `eval_spilled_sliding_rows_inv` against volatile argument/filter expressions
     (`crates/rizzdb-exec/src/window/eval.rs`).
   - Bound and meter `batch_rows` by `OUT_BATCH_BYTES` + `Reservation` in spilled recursive
     `UNION` anti-join (`crates/rizzdb-exec/src/subquery/cte_spool.rs`), and use soft
     `held.try_grow(...)` for optional memoization in `Correlated::eval_row`
     (`crates/rizzdb-exec/src/subquery/apply.rs`).

## References

- `refs/postgres/src/backend/executor/nodeWindowAgg.c`, `refs/postgres/src/backend/parser/gram.y`.

## Outcome

Closed all 5 P0 and 4 P1 findings from the Round 2 blind BARS re-audit across `sql` and `exec-subq`:

- **`sql`:**
  - Wrapped `parse_concat()` inside `parse_window_frame_bound` (`crates/rizzdb-sql/src/parser.rs`)
    with `enter_depth()` / `depth -= 1` so nested window frame bounds obey `Limit::ExprDepth`
    instead of overflowing the thread stack.
  - Added `Limit::Windows` (max 64, `MAX_WINDOWS`) to `crates/rizzdb-sql/src/limits.rs`, enforced
    `Limit::Windows` + `bump_nodes(1)` in `parse_window_clause`, and bounded
    `SqlBinder::resolve_named_window` / `merge_window_spec` (`crates/rizzdb-sql/src/ir.rs`) with
    `Limit::Windows` and $O(1)$ `HashSet<&str>` cycle detection.
- **`exec-subq`:**
  - Included `BoundFrom::TableFunc::args` (both `s.from` and `s.joins`) inside `for_each_expr` and
    `for_each_expr_mut` (`crates/rizzdb-exec/src/subquery/cte.rs`), fixing parameter numbering in
    `max_param`, outer-column rebinding in `split_aggregate::rebind_subquery`, depth shifting in
    `shift_outer`, and deduplicating `bind_outer`.
  - Fixed `range_lower_bound` and `range_upper_bound` (`crates/rizzdb-exec/src/window/frame.rs`)
    to return `(non_null.lo + lo)` (`non_null.hi`) and `(non_null.lo + lo - 1)` (`non_null.lo - 1`)
    so `UNBOUNDED` + offset `RANGE` frames preserve trailing/leading `NULL`s while bounded frames
    exclude them.
  - Validated `WindowFrameBound::Preceding(off_e)` per row in `eval_spilled_last_value_current`
    and skipped two-reader invertible sliding aggregation for volatile expressions in
    `eval_spilled_agg` (`crates/rizzdb-exec/src/window/eval.rs`).
  - Metered and byte-capped `batch_rows` (`OUT_BATCH_BYTES` + `Reservation`) in spilled recursive
    `UNION` anti-join (`crates/rizzdb-exec/src/subquery/cte_spool.rs`) and switched optional
    memoization in `Correlated::eval_row` (`crates/rizzdb-exec/src/subquery/apply.rs`) to soft
    `held.try_grow(...)`.
- **Verification:** Added permanent regression tests in `crates/rizzdb-sql/src/limits.rs`
  (`window_frame_bound_and_named_window_inheritance_respect_limits` + `Limit::Windows` sweep),
  `crates/rizzdb-query/tests/fast/sql/correlated_bound.rs`
  (`correlated_table_func_params_group_by_and_memo_soft_budget`), and
  `crates/rizzdb-query/tests/fast/sql/spill.rs`
  (`window_range_unbounded_nulls_spilled_last_value_volatile_and_recursive_wide_rows`);
  `scripts/check-closeout.py --pre-push` (`--build-only` 16/16 + `--no-build` 7/7) passed green.
