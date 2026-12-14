---
id: ISS-17np
title: "Introduce unified SQL Binder (SlotId) and single TypeCoercion analyzer pass"
status: done
priority: P1
milestone: MS-0029
depends: [ISS-eacx]
created: 2026-12-13
adrs: [ADR-0062]
closed: 2026-12-14
---

# ISS-17np — Introduce unified SQL Binder (SlotId) and single TypeCoercion analyzer pass

## Goal

Five independent type-inference and column-resolution implementations currently coexist across
`crates/rizzdb-sql/src/describe.rs` (`infer_expr_type`), `crates/rizzdb-sql/src/binder.rs`, and
`crates/rizzdb-query/src/sql/expr_eval.rs` (`infer_scan_expr_dt`, `infer_agg_expr_dt`,
`infer_plain_operand_dt`, `infer_empty_meta`). Fixing a typing or scoping edge case in one path
repeatedly left sibling paths out of sync across `MS-0028`.

Introduce a single `AST -> BoundSelect/BoundExpr -> TypeCoercion` frontend pipeline:

- Resolve every table, alias, correlated outer reference, and column into integer
  `ColumnBinding` / `SlotId` coordinates during binding (`refs/duckdb/src/planner/binder.cpp`,
  `refs/duckdb/src/include/duckdb/planner/bound_query_node.hpp`, compact Rust scope design from
  `refs/toydb/src/sql/planner/planner.rs`) so post-bind planning and execution perform zero
  string-based column lookups.
- Run one `TypeCoercion` analyzer pass over the bound IR (`refs/datafusion/datafusion/optimizer/src/analyzer/type_coercion.rs`),
  inserting explicit `Cast` nodes using `ISS-eacx` rules so `DESCRIBE`, planning, vectorized
  evaluation, and row evaluation all consume identically typed expressions.
- Record the typed IR and binding contract in a new ADR.

## Behavior

1. **Unified typed SQL IR and `Binder` (`crates/rizzdb-sql/src/ir.rs`, re-exported from `rizzdb-sql`):**
   - **Integer slot coordinates:** `ScopeId(pub u32)`, `SlotId(pub usize)`, and
     `ColumnBinding { scope: ScopeId, slot: SlotId, depth: u16, data_type: DataType }` replace
     string-based column resolution post-bind. `depth == 0` addresses the active scope;
     `depth > 0` addresses enclosing outer query scopes for correlated subqueries without
     synthetic `__corr_N` string names.
   - **Tri-state expression typing (`ExprType`):** Every `TypedExpr` node carries
     `ExprType::{Known(DataType), Null, Unknown}` so untyped `NULL` literals unify cleanly with
     typed sibling branches while genuinely unknown expressions (`$N` parameters, unresolved
     subqueries) never trigger speculative lossy casts.
   - **Hierarchical `BindScope` & `SqlBinder`:** Resolves `FROM`, `JOIN` (including `NATURAL`
     shadowing and `USING`), CTEs, derived tables, `VALUES`, `UNION`/`INTERSECT`/`EXCEPT`,
     correlated subqueries (collecting `outer_refs: Vec<ColumnBinding>`), `GROUP BY` / `HAVING` /
     `ORDER BY` alias rules, and parameter type inference in one pass producing `BoundSelect` +
     `TypedExpr`.
2. **Single `TypeCoercion` analyzer pass (`crates/rizzdb-sql/src/coercion.rs`, re-exported from `rizzdb-sql`):**
   - `TypeCoercer::coerce_select` and `TypeCoercer::coerce_expr` walk the bound IR once using
     `rizzdb_core::BinaryTypeCoercer` and `select_common_type_opt`:
     - Inserts explicit `TypedExpr::Cast` nodes for mixed-type `CASE`, `COALESCE`, `GREATEST`,
       and `LEAST` branches (using `CastTarget::UnboundedNumeric` when wide decimals exceed
       `DECIMAL(38, 19)`, never coercing `ExprType::Unknown` or incompatible branches).
     - Coerces lossless literals in comparisons (`Value::try_coerce_cmp_literal`) without ever
       inserting lossy `Int64 -> Float64` casts (preserving exact `sql_cmp_mixed` semantics above
       `2^53`).
     - Unifies set-operation (`UNION`/`INTERSECT`/`EXCEPT`) output schemas column-by-column via
       `select_common_type_opt`, inserting explicit `Cast` projections on arms that need widening.
     - Recomputes `BoundSelect::output_schema` so `DESCRIBE`, empty-table metadata, planning,
       vectorized evaluation, and row evaluation observe identical output types.
   - Guaranteed idempotent (`coerce_select(coerce_select(s)) == coerce_select(s)`).
3. **Retire all 5 duplicate type-inference / resolution implementations:**
   - `crates/rizzdb-sql/src/describe.rs`: delegates expression typing (`infer_expr_type`,
     `infer_expr_type_in_meta`, `describe_select`, `describe_returning_items`) to `ir::SqlBinder`
     and `coercion::TypeCoercer`.
   - `crates/rizzdb-sql/src/binder.rs`: uses `ir::SqlBinder` / `SlotId` coordinates and
     `TypeCoercer` when binding `SelectStmt` to `LogicalPlan`.
   - `crates/rizzdb-query/src/sql/expr_eval.rs`: removes duplicate `infer_scan_expr_dt`,
     `infer_agg_expr_dt`, `infer_plain_operand_dt`, `fold_inferred_common_dt`,
     `wrap_branch_common_dt`, and `unify_float_branches_in_expr`, routing branch coercion,
     empty-result metadata, aggregate expression typing, and mixed-comparison detection through
     `rizzdb_sql::ir` + `rizzdb_sql::coercion`. Adds `SlotId`-indexed `eval_typed_expr`.
   - `crates/rizzdb-query/src/sql/vec_expr.rs`: compiles `CompiledExpr` from `TypedExpr` using
     integer `ColumnBinding.slot.0` coordinates and `TypedExpr::expr_type()` with zero post-bind
     string column lookups.
   - `crates/rizzdb-query/src/sql/subquery.rs`: delegates scalar/correlated type inference to
     `rizzdb_sql::ir`.
4. **ADR:** Records the unified `AST -> BoundSelect/TypedExpr (SlotId) -> TypeCoercion` contract in
   a new accepted ADR (`ADR-0062`).

## Tests

- `rizzdb-sql`:
  - Unit tests for `SqlBinder`: single-table and multi-table `SlotId`/`ScopeId` binding,
    `NATURAL JOIN` shadowing, `USING`, correlated outer-reference `depth` + `outer_refs`, CTEs,
    derived tables, and set-operation output schema unification.
  - Unit tests for `TypeCoercer`: `CASE`/`COALESCE`/`GREATEST`/`LEAST` mixed numeric & temporal
    branch coercion, `Unknown` branch non-coercion, lossless comparison literal coercion (and
    preservation of exact `Int64`/`Float64` comparisons above `2^53`), `UNION` arm widening, and
    idempotence (`coerce(coerce(x)) == coerce(x)`).
  - Consistency test verifying `describe_stmt`, `BoundSelect::output_schema`, `vec_expr`, and
    `eval_typed_expr` produce identical types and values on mixed-type queries.
- Full `scripts/check-closeout.py --pre-push` (plus `rizzdb-query` SQL suites).

## Outcome

- Added `crates/rizzdb-sql/src/ir.rs` (`ScopeId`, `SlotId`, `ColumnBinding`, `ExprType`,
  `BindScope`, `TypedExpr`, `BoundSelect`, `SqlBinder`) and `crates/rizzdb-sql/src/coercion.rs`
  (`TypeCoercer`, `bind_and_coerce_select`, `coerce_select_branches_in_meta`), re-exported from
  `rizzdb-sql`.
- Recorded the unified SQL IR, integer slot binding, and lossless `TypeCoercion` contract in
  accepted `ADR-0062`.
- Retired duplicate type-inference and column-resolution implementations across all sibling paths:
  - `crates/rizzdb-sql/src/describe.rs`: delegated `infer_expr_type`, `infer_expr_type_in_meta`,
    and `agg_output_type` to `ir::SqlBinder` + `coercion::TypeCoercer` (~190 LOC removed).
  - `crates/rizzdb-query/src/sql/vec_expr.rs`: migrated `CompiledExpr` compilation to consume
    `TypedExpr` directly via integer `ColumnBinding.slot.0` coordinates with zero string column
    lookups post-bind.
  - `crates/rizzdb-query/src/sql/expr_eval.rs`: retired duplicate `infer_scan_expr_dt`,
    `infer_agg_expr_dt`, `infer_plain_operand_dt`, `fold_inferred_common_dt`,
    `wrap_branch_common_dt`, and `unify_float_branches_in_expr` (~550 LOC removed), delegated
    `unify_float_branch_exprs` to `rizzdb_sql::coerce_select_branches_in_meta`, and added
    `SlotId`-indexed `eval_typed_expr`.
- Outlined heavy subquery/case/func match arms with `#[inline(never)]` to keep debug stack frames
  bounded under deep expression chains (`MAX_EXPR_DEPTH`).
- Verification: `scripts/check-closeout.py --pre-push` passed 8/8 steps (1553/1553 tests, including
  6 new unit tests in `rizzdb-sql::coercion::tests` and cross-path parity test in
  `rizzdb-query::sql::expr_eval::typed_ir_tests`).


