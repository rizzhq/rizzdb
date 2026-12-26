---
id: IS-xkmk
title: "Add RAII SpeculativeGuard for non-latching spill fallbacks and enforce PreAggJoin TopN infallibility"
status: done
priority: P1
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-xkmk — Add RAII SpeculativeGuard for non-latching spill fallbacks and enforce PreAggJoin TopN infallibility

## Goal

Close all Round 6 blind BARS findings in `exec-core` (plus the remaining `txn-core` P2) systemically:

1. **By-construction RAII `SpeculativeGuard` (`Resources` + `Statement`):** `SoftResources` alone could not stop storage-layer `Txn::scan` / `Txn::pk_points` (`ReadBudget::grow` calling `Statement::reserve` directly) or `charged()` inside speculative fallback paths (`PreAggJoin::try_run`, `SelectPlan::try_run_late_top_n`, `eval_with_subqueries` `soft_in`) from latching `Statement::account.exceeded`. Add `SpeculativeGuard` on `Resources` backed by `Statement::speculative_depth` so any `MemoryBudgetExceeded` inside a speculative pre-emit scope enforces the exact limit and rolls back without latching `Statement` (while `QueryCancelled`/timeout still latches unconditionally).
2. **`PreAggJoin::plan_top_n` Stage-1 infallibility:** Enforce `expr_is_stage1_infallible` on `pre_having` and every `order_by` expression inside `remap_stage1` so fallible expressions (`10 / (COUNT(*) - 1)`, `CAST(MIN(f.txt) AS BIGINT)`) never execute on unmatched `fact` groups before joining dimensions.
3. **`txn/read.rs` `Prefilter::Rows` own-write exclusion:** Make `scan_range_filter_limit_columns` honor `Prefilter::Rows` exclusion on uncommitted own writes (matching `ordered.rs`).

## References

- `refs/duckdb/src/storage/buffer/buffer_manager.cpp` (budget-scoped spillable fallback accounting)
- `refs/postgres/src/backend/optimizer/plan/planner.c` (pre-join pushdown safety constraints for fallible expressions)

## Outcome

- Added `Resources::enter_speculative_raw` / `exit_speculative_raw` and `#[must_use] pub struct SpeculativeGuard<'a>` in `crates/rizzdb-core/src/ctx.rs`, wired `speculative_depth: AtomicUsize` in `crates/rizzdb-query/src/budget.rs` (`Statement::reserve` passes `latch = speculative_depth == 0`), and forwarded hooks through `QueryCtxBudget`, `QueryCtx`, and `SoftResources` in `crates/rizzdb-exec/src/ctx.rs`.
- Guarded `PreAggJoin::try_run` (`crates/rizzdb-exec/src/pre_agg_join/mod.rs`), `SelectPlan::try_run_late_top_n` (`crates/rizzdb-exec/src/select/fast_paths.rs`), and `eval_with_subqueries` `soft_in` (`crates/rizzdb-exec/src/subquery/mod.rs`) with `SpeculativeGuard` when spillable fallback is available.
- Added `expr_is_stage1_infallible(&out)` to `remap_stage1` in `PreAggJoin::plan_top_n` (`crates/rizzdb-exec/src/pre_agg_join/plan.rs`).
- Made `scan_range_filter_limit_columns` (`crates/rizzdb-txn/src/txn/read.rs`) honor `Prefilter::Rows` exclusion on own writes identically to `ordered.rs`.
- Added unit and integration tests covering `SpeculativeGuard` nesting/cancel-latching (`budget.rs`), `PreAggJoin` Top-N fallible `HAVING`/`ORDER BY`, tight-budget Stage-1 `PreAggJoin` + late-TopN fallback (`pre_agg_join_and_blob_oracle.rs`), and `Prefilter::Rows` own-write exclusion (`read_bounds.rs`).
