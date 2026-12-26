---
id: IS-01z1
title: "Fix verify skipped-blob count guard, schema-qualified describe, ANY/ALL array check, and grouped short-circuit deferral"
status: done
priority: P1
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-01z1 — Fix verify skipped-blob count guard, schema-qualified describe, ANY/ALL array check, and grouped short-circuit deferral

## Goal

Close all 9 remaining P1 findings surfaced by the R8 independent blind BARS audit across `seg-orch`,
`sql`, `exec-subq`, and `exec-core`:

1. **`seg-orch` (`verify/cross.rs`, `ordered.rs`, `segment/eval.rs`):**
   - Track `skipped_rows` when `.blb` bounds or `resolve_row` fail during cross-structure scanning
     and gate `verify_bitmap_indexes` / `verify_fts_indexes` sample-count equality checks on
     `skipped_rows == 0` so mixed inline/out-of-row tables never emit spurious `IndexMismatch` on
     transient `.blb` `Error::Io`.
   - Poll `self.check_cancel()?` inside `for_each_table_write` in `index_read` and `index_read_rev`
     and remove the unused unmetered `SegmentFacetSets::into_filter_candidates` helper.
2. **`sql` (`describe.rs`, `ir/bind_expr.rs`, `ir/helpers.rs`, `exec/funcs/helpers.rs`):**
   - Strip non-`public` schema prefixes via `rizzdb_core::split_schema_name(&def.name).1` in
     `describe.rs::table_scope` so `UPDATE s.t ... WHERE t.col = $1` matches `RowBinder`.
   - Reject concrete non-array, non-text RHS operands for `PG_CMP_ANY_ARRAY` / `PG_CMP_ALL_ARRAY`
     at both bind time (`ir/bind_expr.rs`) and runtime (`exec/funcs/helpers.rs`), reject non-boolean
     operands in `IS [NOT] TRUE/FALSE` at bind time, and reject window functions in `LIMIT`/`OFFSET`.
3. **`exec-subq` (`subquery/split.rs`):**
   - Respect `!in_guard` inside `rebind_group_expr` so guarded `CASE`/`AND`/`OR`/`COALESCE`
     branches alongside correlated subqueries are not hoisted unconditionally into `agg.projections`.
4. **`exec-core` (`join/plan.rs`, `join/mod.rs`, `pre_agg_join/{mod,stage2}.rs`, `spill.rs`, `fts.rs`, `select/fast_paths.rs`):**
   - Guard `JoinPlan::open`'s `fill_window()` in `SpeculativeGuard` and fall back to `GraceJoinStep`
     on `MemoryBudgetExceeded` when spill storage is available.
   - Extract `pre_agg_join/stage2.rs` with shared `next_dim_chunk_size` and `probe_dim_chunk`
     helpers so both `StreamingDimLookup` and `TopNStage2Iter` prime their first batch inside
     `SpeculativeGuard`, bound `pk_points` chunk sizes by observed fetched dimension row width and
     `remaining_bytes()` on both matched and zero-match (`Ok(None)`) chunks, and speculatively
     halve chunk size on multi-row OOM.
   - Meter `Groups::new` bucket capacity and `Vec<SqlSetKey>` heap bytes incrementally on `held`
     before hash-map allocation (shrinking on dense i64 conversion and rolling back on fallback).
   - Poll `self.rc.check_cancel()?` inside `SpilledDistinctIter::next_batch`'s duplicate drain loop.
   - Wrap `fts::open` `top_k` tie-page materialization and `try_late_fts_top_k_ties` phase-2
     `rows_by_id` in `SpeculativeGuard` with streaming/spill fallback on `MemoryBudgetExceeded`.

## References

- `refs/postgres/src/backend/parser/parse_expr.c` (`op ANY/ALL (array)` requires array RHS; `IS TRUE`
  requires boolean operand; `LIMIT`/`OFFSET` forbids window functions).
- `refs/postgres/src/backend/optimizer/plan/subselect.c` (preserving short-circuit guards above
  aggregation).
- `refs/duckdb/src/execution/operator/join/physical_hash_join.cpp` &
  `refs/datafusion/datafusion/physical-plan/src/joins/hash_join/exec.rs` (pre-allocation memory
  reservation for join build hash tables and adaptive spill fallback).

## Outcome

- Tracked `skipped_rows` in `verify/cross.rs` and gated bitmap/FTS sample-count equality checks on
  `skipped_rows == 0`, added `check_cancel` polling in `ordered.rs` `index_read`/`index_read_rev`,
  and removed unused `SegmentFacetSets::into_filter_candidates`.
- Fixed `describe.rs::table_scope` schema-prefix stripping via `split_schema_name`, enforced array
  RHS for `PG_CMP_ANY_ARRAY`/`PG_CMP_ALL_ARRAY` in both binder and runtime evaluator, added
  bind-time `IS [NOT] TRUE/FALSE` boolean validation and `LIMIT`/`OFFSET` window rejection.
- Guarded `rebind_group_expr` pushdown with `!in_guard` in `subquery/split.rs`.
- Wrapped `JoinPlan::open` `fill_window()`, `fts::open` `top_k` tie-page, and
  `try_late_fts_top_k_ties` phase-2 `rows_by_id` in `SpeculativeGuard` spill/streaming fallbacks;
  extracted `pre_agg_join/stage2.rs` with adaptive budget-bounded dimension chunking and speculative
  halving; metered `Groups::new` hash capacity and `Vec<SqlSetKey>` heap bytes incrementally; and
  added `check_cancel()` polling in `SpilledDistinctIter::next_batch`.
- Extended permanent regression tests in `verify_scrub.rs`, `type_integrity_and_planner_oracle.rs`,
  `subquery_and_setop_oracle.rs`, `fts.rs`, and `spill.rs`; verified with
  `scripts/check-closeout.py --pre-push` and `scripts/records.py check`.
