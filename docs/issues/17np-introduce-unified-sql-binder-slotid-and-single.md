---
id: ISS-17np
title: "Introduce unified SQL Binder (SlotId) and single TypeCoercion analyzer pass"
status: planned
priority: P1
milestone: MS-0029
depends: [ISS-eacx]
created: 2026-12-13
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
