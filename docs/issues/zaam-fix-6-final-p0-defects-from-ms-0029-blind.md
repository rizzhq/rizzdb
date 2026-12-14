---
id: ISS-zaam
title: "Fix 6 final P0 defects from MS-0029 blind verification audit"
status: done
priority: P0
milestone: MS-0029
depends: []
created: 2026-12-14
closed: 2026-12-14
---

# ISS-zaam — Fix 6 final P0 defects from MS-0029 blind verification audit

## Goal

Fix the 6 P0 and 2 P1 defects identified by the blind 4-domain verification audit on `e6339f0`:

1. **D1 P0-1 (`rizzdb-index/src/facets.rs`)**: Chunk dirty-row rechecks (`RECHECK_CHUNK = 4_096`) with `check_query_cancel()?` in `facet_counts`, `facet_matched_rows`, and `bitmap_scan` so cooperative cancellation is honored during large dirty-row scans.
2. **D1 P1-1 (`rizzdb-query/src/facets/sort_rows.rs`)**: Drop `out_guard` before charging `crate::budget::charge(...)` on final handoff to avoid a transient 2× double-charge against `QueryMemoryPool`.
3. **D2 P0-1 & P1-1 (`rizzdb-core/src/schema.rs`)**: Promote `MAX_CONSTRAINT_EXPR_BYTES` (16 KiB) and `MAX_TABLE_CONSTRAINT_EXPR_BYTES` (64 KiB) to module constants, enforce them across `TableDef::evolve` (`AddColumn`, `AddColumnBounded`, `RenameColumn` CHECK rewriting with checked pre-allocation length) and `TableDef::validate`.
4. **D3 P0-1 (`rizzdb-sql/src/ir.rs`)**: Enforce `MAX_COLUMNS` on `scope.entries` and `projections` and call `check_query_cancel()?` per CTE in `SqlBinder::bind_select` so doubling CTEs inside subqueries fail cleanly with `InvalidQuery`.
5. **D3 P0-2 (`rizzdb-sql/src/coercion.rs`)**: Extend the coercion `BindScope` with right-hand table columns (`SqlBinder::table_ref_schema`) when coercing `ON` predicates for `JoinKind::Semi` and `JoinKind::Anti`.
6. **D3 P0-3 (`rizzdb-query/src/sql/subquery/mod.rs`)**: Resolve derived tables (`tr.subquery`), table functions (`tr.table_func`), and local CTEs in `expanded_untyped_null_mask` without falling through to `vr.table_id(&tr.name)` on same-named base tables.
7. **D4 P0-1 (`rizzdb-query/src/sql/fts_pushdown.rs`)**: Cap `TopKBm25Plan` to `offset + limit <= 4_096`, reserve `scored` / `page` / `allowed` allocations in `BudgetGuard`, and chunk `fetch_rows_columns` at 256 rows with per-chunk `BudgetGuard` + `check_cancel()?`.

## Outcome

Fixed all 6 P0 and 2 P1 defects from the blind verification audit on `e6339f0`:
- Chunked dirty-row facet rechecks (`RECHECK_CHUNK = 4_096`) with `check_query_cancel()?` in `crates/rizzdb-index/src/facets.rs` and eliminated the transient 2× `QueryMemoryPool` double-charge in `crates/rizzdb-query/src/facets/sort_rows.rs`.
- Promoted `MAX_CONSTRAINT_EXPR_BYTES` (16 KiB) and `MAX_TABLE_CONSTRAINT_EXPR_BYTES` (64 KiB) to module constants in `crates/rizzdb-core/src/schema.rs` and enforced them across `TableDef::evolve` (`AddColumn`, `AddColumnBounded`, `RenameColumn` with checked pre-allocation CHECK rewrite length) and `TableDef::validate`.
- Enforced `MAX_COLUMNS` on `scope.entries` and `projections` plus cooperative `check_query_cancel()?` per CTE in `SqlBinder::bind_select` (`crates/rizzdb-sql/src/ir.rs`).
- Added `SqlBinder::table_ref_schema` and extended `coerce_select_branches_in_meta` (`crates/rizzdb-sql/src/coercion.rs`) to include right-hand table columns when coercing `LEFT SEMI`/`LEFT ANTI JOIN ON` expressions.
- Updated `expanded_untyped_null_mask` (`crates/rizzdb-query/src/sql/subquery/mod.rs`) to resolve derived tables, table functions, and local CTEs directly without colliding with same-named base tables.
- Capped `TopKBm25Plan` to `offset + limit <= 4_096`, metered `scored`/`page`/`allowed` allocations in `BudgetGuard`, and chunked Top-K row hydration at 256 rows with per-chunk `BudgetGuard` + `check_cancel()?` in `crates/rizzdb-query/src/sql/fts_pushdown.rs`.
- Added regression coverage (`verification_round3_p0_regressions` in `crates/rizzdb-query/tests/fast/sql/fts.rs`).
- Verified with `scripts/check-closeout.py --pre-push`: all 8 steps passed (`1569/1569` nextest `ci` tests).

