---
id: IS-8qr5
title: "Fix cross-type Array comparison/hashing, complete SpeculativeGuard across spillable operators, and fix PreAggJoin float/TopN overflow"
status: done
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-8qr5 — Fix cross-type Array comparison/hashing, complete SpeculativeGuard across spillable operators, and fix PreAggJoin float/TopN overflow

## Goal

Resolve all remaining Round 7 blind BARS findings across `exec-core` and `core` systemically:

1. **Cross-type array comparison, ordering, set equality, and hashing (P0):** `SELECT ARRAY[1::int] = ARRAY[1::bigint]` panicked in `Value::sql_cmp` (`assert!(self.same_type(other))`) via `Value::sql_cmp_mixed`, and `INT[]` vs `BIGINT[]` hash joins / `GROUP BY` / `DISTINCT` / `UNION` silently returned mismatched hashes/equality via `ArrayVal::eq`/`Hash` including `elem_tag()`. Add single-authority `ArrayVal::{same_sql_family, cmp_mixed, order_cmp, sql_set_eq, sql_set_hash}` using SQL element compatibility families and wire `Value::Array` through `Value::{sql_cmp, sql_cmp_mixed, sql_order_cmp, sql_set_eq, sql_set_hash}` (also fixing `-0.0` vs `+0.0` in `ArrayVal::PartialEq`).
2. **Complete `SpeculativeGuard` and spill headroom across all spillable in-memory paths (P1):** Guard `Build::try_new`, `JoinPlan::open`, `GraceJoinStep::new`, `Aggregate::{fold_kernel, fold_rows}`, and `try_late_fts_top_k_ties` with `SpeculativeGuard` + `MemoryBudgetExceeded` spill fallback, and add proactive batch-headroom spilling to `UnionDistinctIter` so `seen` never starves upstream `input.next()`.
3. **`PreAggJoin` float & widened-`SUM` overflow soundness (P1):** Remove `Float32`/`Float64` `BinOp` (`Add`/`Sub`/`Mul`) from `expr_is_stage1_infallible` (finite float arithmetic can throw `NumericOverflow` on unmatched fact rows), and guard `PreAggJoin::run_top_n` inside `SpeculativeGuard` with a runtime narrow-`SUM` overflow check across Stage-1 batches so any overflowing group falls back to full Stage-2 dim join before narrowing (preserving Top-N performance on non-overflowing queries while never hiding `NumericOverflow` on matched groups beyond `LIMIT`/`HAVING`).
4. **Cancellable `LIKE` on dictionary-encoded columns (P2):** Replace uncancellable `compiled.matches(s)` on `ColumnVec::Dict` in `eval_like_const` with `try_dict_match_lut` + `compiled.matches_with_cancel`.

## References

- `refs/postgres/src/backend/utils/adt/arrayfuncs.c` (`array_cmp`, `array_eq`, inner-`NULL` ordering)
- `refs/duckdb/src/execution/operator/join/physical_hash_join.cpp` (in-memory hash build -> external partition fallback)
- `docs/records/adr/0026-type-system.md`, `docs/records/adr/0079-pre-agg-join.md`, `docs/records/adr/0080-query-memory-accounting-and-spilling.md`, `docs/records/adr/0104-arrays.md`

## Outcome

- Added single-authority `ArrayVal::{same_sql_family, cmp_mixed, order_cmp, sql_set_eq, sql_set_hash}` in `crates/rizzdb-core/src/array_val.rs` (also fixing `-0.0` vs `+0.0` in `ArrayVal::PartialEq`) and wired `Value::Array` through `Value::{sql_cmp, sql_cmp_mixed, sql_order_cmp, sql_set_eq, sql_set_hash}` (`crates/rizzdb-core/src/types.rs`, `crates/rizzdb-core/src/value.rs`). Cross-type compatible array comparisons, ordering, `IS DISTINCT FROM`, `NULLIF`, hash joins, `GROUP BY`, `DISTINCT`, and `UNION` now work without panicking or hash mismatches, while incompatible array families return `Error::InvalidQuery`.
- Guarded all remaining spillable speculative in-memory paths with `SpeculativeGuard` and `MemoryBudgetExceeded` spill fallback: `Build::try_new` (`join/mod.rs`), `JoinPlan::open` (`join/plan.rs`), `GraceJoinStep::new` (`join/spill.rs`), `Aggregate::{fold_kernel, fold_rows}` (`aggregate.rs`), `PreAggJoin::run_top_n` (`pre_agg_join/mod.rs`), and `try_late_fts_top_k_ties` (`select/fast_paths.rs`), and added proactive batch-headroom spilling to `UnionDistinctIter` (`set_op.rs`).
- Removed `Float32`/`Float64` `BinOp` (`Add`/`Sub`/`Mul`) from `expr_is_stage1_infallible` (`pre_agg_join/plan.rs`) and added a runtime narrow-`SUM` overflow check across Stage-1 batches in `PreAggJoin::run_top_n` (`pre_agg_join/mod.rs`) that bails out to full Stage-2 dim join whenever any group overflows its narrow `SUM` target.
- Replaced uncancellable `compiled.matches(s)` on `ColumnVec::Dict` in `eval_like_const` with `try_dict_match_lut` + `compiled.matches_with_cancel` (`vector/eval.rs`, `vector/case.rs`).
- Verified with permanent regressions in `type_integrity_and_planner_oracle.rs`, `pre_agg_join_and_blob_oracle.rs`, `spill.rs`, and `fts.rs`, plus full `scripts/check-closeout.py --pre-push` (16/16 build + 7/7 test steps, 1900/1900 `nextest` ci tests, `xtask health --check`, `xtask check-disallowed`).
