---
id: IS-ptzd
title: "Fix window/decorrelate P0 wrong results, subquery/CTE/window bounds, and SQL binder/quoting P1s"
status: done
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-ptzd — Fix window/decorrelate P0 wrong results, subquery/CTE/window bounds, and SQL binder/quoting P1s

## Goal

Close every P0/P1 finding surfaced by the blind BARS re-audit in `exec-subq` and `sql`:

1. **`exec-subq` P0 correctness fixes:**
   - Reset active sliding window state on empty frames (`None`) in `eval_agg_sliding_invertible`
     (`crates/rizzdb-exec/src/window/eval.rs`) so `[Some((0,5)), None, Some((2,5))]` computes the
     exact aggregate instead of returning empty/`NULL`.
   - Enforce empty-frame semantics in spilled `FIRST_VALUE` and `LAST_VALUE`
     (`eval_spilled_value_nav`) matching in-memory execution.
   - Guard `decorrelate::semi_join` (`crates/rizzdb-exec/src/decorrelate.rs`) with
     `crate::window::has_windows(sub)` so correlated predicates are never hoisted out of window
     functions inside `IN (SELECT ...)`.
2. **`exec-subq` P1 resource-bound & robustness fixes:**
   - Retain `Sub::value` `Reservation` across `substitute()` and outer `WithSubqueries` execution
     (moving sets instead of cloning).
   - Chunk `CorrelatedLeftJoin::run` output at `OUT_BATCH_ROWS`/`OUT_BATCH_BYTES` with inner-loop
     `check_cancel()`.
   - Meter `eval_partition_in_mem` temporary argument vectors and `out` incrementally.
   - Add `check_cancel()` in recursive CTE drain/merge loops, stream already-sorted `seen_spill`
     in `O(N)`, enforce recursive iteration & spill-size safety caps, and reject `NaN`/`inf`/
     overflow in `parse_pg_interval_micros`.
3. **`sql` P1 fixes:**
   - Save and reset `SqlBinder::in_window` in `bind_select_boxed` (covering nested subqueries and
     views).
   - Quote niladic SQL keywords (`current_timestamp`, `current_date`, `current_user`,
     `session_user`, `current_schema`, etc.) in `quote_sql_ident_if_needed`.
   - Align `MAX_BOUND_NODES` (`262_144`, `2 * Limit::AstNodes`) so ~20,000-item `IN` lists bind
     cleanly while exponential view DAGs remain capped.

## References

- `refs/postgres/src/backend/executor/nodeWindowAgg.c`, `refs/postgres/src/backend/utils/adt/ruleutils.c` (`quote_identifier`).

## Outcome

Closed all P0 and P1 findings from the blind BARS re-audit across `exec-subq` and `sql`:

1. **`exec-subq` P0 correctness fixes:**
   - Reset active sliding window state on empty frames (`None`) and disjoint jumps in
     `eval_agg_sliding_invertible` (`crates/rizzdb-exec/src/window/eval.rs`), fixing dropped rows
     on `[Some((0,5)), None, Some((2,5))]`.
   - Enforced empty-frame semantics in `eval_spilled_value_nav` for spilled `FIRST_VALUE` and
     `LAST_VALUE` (emitting `NULL` for empty `ROWS` prefixes/suffixes and guarding `CurrentRow`
     start bounds).
   - Guarded `decorrelate::semi_join` (`crates/rizzdb-exec/src/decorrelate.rs`) with
     `crate::window::has_windows(sub)` so correlated predicates are never hoisted out of window
     functions inside `IN (SELECT ...)`.
2. **`exec-subq` P1 resource-bound & robustness fixes:**
   - Returned `Reservation` from `Sub::value` (`crates/rizzdb-exec/src/subquery/mod.rs`) and moved
     `sets` in `substitute()` so uncorrelated `IN`/`ARRAY`/scalar subquery allocations remain
     metered until outer execution completes.
   - Chunked `CorrelatedLeftJoin::run` (`crates/rizzdb-exec/src/subquery/apply.rs`) at
     `OUT_BATCH_ROWS`/`OUT_BATCH_BYTES` with inner-loop `check_cancel()`.
   - Metered `eval_partition_in_mem` temporary argument vectors (`vals`/`arg_vals`) and `out`
     incrementally.
   - Added `check_cancel()` to recursive CTE drain/merge loops (`crates/rizzdb-exec/src/subquery/cte_spool.rs`),
     streamed already-sorted `seen_spill` in `O(N)` (`seen_spill_sorted`), enforced
     `MAX_RECURSIVE_CTE_ITERATIONS` (`10_000_000`) and `MAX_RECURSIVE_SPILL_BYTES` (`512 MiB`),
     and rejected `NaN`/`inf`/overflow in `parse_pg_interval_micros`.
3. **`sql` P1 fixes:**
   - Saved and reset `SqlBinder::in_window` in `bind_select_boxed` (`crates/rizzdb-sql/src/ir.rs`),
     quoted niladic SQL keywords (`current_timestamp`, `current_date`, `current_user`,
     `session_user`, `current_schema`, etc.) in `quote_sql_ident_if_needed`
     (`crates/rizzdb-sql/src/lib.rs`), and aligned `MAX_BOUND_NODES` to `262_144`
     (`2 * Limit::AstNodes`).
4. **Verification:**
   - Permanent regression tests added in `crates/rizzdb-sql/src/lib.rs` and
     `crates/rizzdb-query/tests/fast/sql/spill.rs`; `cargo xtask check-disallowed`,
     `cargo xtask health --check`, and `scripts/check-closeout.py --pre-push` pass cleanly.
