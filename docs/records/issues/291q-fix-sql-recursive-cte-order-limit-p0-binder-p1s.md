---
id: IS-291q
title: "Fix sql recursive CTE ORDER/LIMIT P0, binder P1s, and exec-subq Decimal RANGE, lazy subqueries, decorrelate, window/apply spill"
status: done
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-291q — Fix sql recursive CTE ORDER/LIMIT P0, binder P1s, and exec-subq Decimal RANGE, lazy subqueries, decorrelate, window/apply spill

## Goal

Close the 1 P0 and 11 P1 findings surfaced by the Round 3 independent blind BARS re-audit across
`sql` and `exec-subq`:

1. **`sql` (1 P0 + 5 P1):**
   - **P0:** Preserve (or apply on the combined recursive CTE result) trailing `ORDER BY`, `LIMIT`,
     `OFFSET`, `limit_expr`, and `offset_expr` on recursive CTEs in `bind_select_ctes`
     (`crates/rizzdb-sql/src/ir.rs`) instead of silently clearing them.
   - Use `resolve_col_expr` instead of `resolve_col` for `OrderTarget::Col` in
     `bind_select_after_from` (`ir.rs`) so `NATURAL FULL JOIN ... ORDER BY <common_col>` sorts by
     `COALESCE(left, right)`.
   - Coerce `select.limit_expr` and `select.offset_expr` in `TypeCoercer::coerce_select`
     (`crates/rizzdb-sql/src/coercion.rs`).
   - Update `finalize_expr` (`crates/rizzdb-sql/src/bound.rs`) to finalize `ExprType::Null` on
     `TypedExpr::Window`, `BinOp`, and null-propagating scalar functions (`ABS`, `ROUND`, `FLOOR`,
     `CEIL`, `MOD`, etc.).
   - Fix `bind_insert` (`bound.rs`) to coerce and type-check `INSERT INTO t SELECT ...` whenever
     `sel.output_schema.len() <= slots.len()` (omitted trailing default columns).
   - Reject `LATERAL` in `parse_table_ref` (`crates/rizzdb-sql/src/parser.rs`) with
     `Error::Unsupported` instead of silently eating the keyword.
2. **`exec-subq` (6 P1):**
   - Compute exact `Decimal` add/sub bounds in `compare_cand_to_bound`
     (`crates/rizzdb-exec/src/window/frame.rs`) instead of falling back to `f64`.
   - Evaluate uncorrelated subqueries in `Statement::WithSubqueries` (`subquery/mod.rs`) lazily on
     first reference so `CASE WHEN false` and 0-row outer scans preserve short-circuit semantics.
   - Skip semi/anti-join decorrelation in `decorrelate.rs` when `sub.is_volatile()` or
     `!sub.locking.is_empty()`.
   - Guard correlated subqueries inside `COALESCE` arguments in `pull_guarded`
     (`crates/rizzdb-exec/src/subquery/split.rs`).
   - Meter `peer_groups`/`row_peer` in `window/eval.rs`, fall back from `InMem` to `Spilled` (or
     spill proactively) before `eval_partition_in_mem` trips `MemoryBudgetExceeded`, and close
     spilled-frame coverage gaps where feasible (with accurate budget diagnostics).
   - Meter `UNNEST`/`GENERATE_SUBSCRIPTS` (`table_func.rs`), meter/spill uncorrelated `IN`
     (`subquery/mod.rs`, including `HashSet` overhead), and make `CorrelatedLeftJoin`
     (`subquery/apply.rs`) spillable under tight memory budgets.

## References

- `refs/postgres/src/backend/parser/parse_cte.c`,
  `refs/postgres/src/backend/executor/nodeWindowAgg.c`,
  `refs/postgres/src/backend/executor/nodeSubplan.c`.

## Outcome

Closed 1 P0 and 11 P1 findings across `sql` and `exec-subq`:

- **`sql`:**
  - Rejected top-level `ORDER BY`, `LIMIT`, `OFFSET`, and `FOR UPDATE/SHARE` on recursive CTEs in `bind_select_ctes` (`crates/rizzdb-sql/src/ir.rs`) with `Error::Unsupported`, matching PostgreSQL (`refs/postgres/src/backend/parser/parse_cte.c:974-997`).
  - Used `resolve_col_expr` for `OrderTarget::Col` in `ir.rs` so `NATURAL FULL JOIN ... ORDER BY <common_col>` sorts on `COALESCE(left, right)`.
  - Coerced `limit_expr` and `offset_expr` in `TypeCoercer::coerce_select` (`coercion.rs`).
  - Finalized remaining `ExprType::Null` nodes (`BinOp`, `Window`, `Case`, `COALESCE`/`NULLIF`/`GREATEST`/`LEAST`, and other scalar `Func` calls) in `finalize_expr` (`bound.rs`).
  - Fixed `bind_insert` (`bound.rs`) and `Insert::run` (`crates/rizzdb-exec/src/dml.rs`) to accept and coerce `INSERT INTO t SELECT ...` omitting trailing default columns (`arity <= slots.len()`).
  - Rejected `LATERAL` in `parse_table_ref` (`parser.rs`) with `Error::Unsupported`.
- **`exec-subq`:**
  - Added exact `Decimal` add/sub/cmp in `compare_cand_to_bound` (`crates/rizzdb-exec/src/window/frame.rs`).
  - Routed guarded/volatile uncorrelated subqueries (`CASE`/`COALESCE`/`AND`/`OR`) through `Apply` (including `FROM`-less `width == 0` queries) and handled 0-row `FROM` `CardinalityViolation` in `eval_with_subqueries` (`subquery/mod.rs`, `subquery/split.rs`, `subquery/apply.rs`).
  - Skipped semi/anti-join decorrelation in `decorrelate.rs` when `sub.is_volatile() || !sub.locking.is_empty()`.
  - Added `COALESCE` short-circuit guard in `pull_guarded` (`subquery/split.rs`).
  - Metered `peer_groups`/`row_peer` in `window/eval.rs`, added proactive 50%-headroom spill + `InMem -> Spilled` fallback in `window/spool.rs`, added spilled `FIRST_VALUE` for `CURRENT ROW AND UNBOUNDED FOLLOWING`, fixed spilled budget diagnostics, and split spilled evaluators into `crates/rizzdb-exec/src/window/spilled.rs` to stay under the 1,500 LOC file limit.
  - Metered `UNNEST`/`GENERATE_SUBSCRIPTS` via `parse_pg_array_metered` (`subquery/table_func.rs`), deduplicated/metered `Kind::In` with soft headroom-checked `JoinKind::Semi` spill fallback (`subquery/mod.rs`), and converted `CorrelatedLeftJoin::run` right-side materialization to spillable `CteSpoolBuilder` (`subquery/apply.rs`).
- **Verification:** Added `sql_recursive_cte_order_limit_and_binder_fixes` and `exec_subq_decimal_range_lazy_subqueries_decorrelate_and_spill_fixes` in `crates/rizzdb-query/tests/fast/sql/spill.rs`; full `scripts/check-closeout.py --pre-push` (`16/16` build + `7/7` run including `pg-regress` 3,862/0 and SQLAlchemy/psycopg 433/0) passed.


