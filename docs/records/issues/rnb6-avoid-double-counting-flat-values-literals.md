---
id: IS-rnb6
title: "Avoid double-counting flat VALUES literals against Limit::AstNodes in bulk INSERT"
status: done
priority: P2
depends: []
created: 2026-12-25
closed: 2026-12-25
---

# IS-rnb6 — Avoid double-counting flat VALUES literals against Limit::AstNodes in bulk INSERT

## Goal

In `crates/rizzdb-sql/src/parser.rs`, multi-row `INSERT INTO ... VALUES (...), (...)` currently
counts every row (`parse_insert`) AND double-counts every non-decimal, non-`DEFAULT` value
(`parse_insert_value` calls `bump_nodes(1)` and then calls `parse_expr()` -> `enter_depth()` ->
`bump_nodes(1)` again, plus extra nodes for unary minus). As a result, a standard 5,000-row ×
16-column bulk `INSERT` (80,000 flat scalar literals, ~170k tokens — under one third of
`Limit::Tokens = 524,288`) consumes >165,000 AST nodes and fails with `statement expression exceeds
maximum complexity (131072 nodes)` (surfaced in `IS-nw6x` GCE `compare-write` run `51838572705`).

Eliminate the double-counting in `parse_insert_value` / `parse_insert` (and `parse_update_expr`
where applicable) so flat scalar literals in `VALUES` rows (e.g. `NULL`, `BOOL`, `INT`, `FLOAT`,
`TEXT`, signed numeric literals, `DEFAULT`, `DecimalText`) do not exhaust `Limit::AstNodes`
prematurely, while keeping `Limit::Tokens`, `Limit::Columns`, `Limit::ExprDepth`,
`Limit::TreeDepth`, `Limit::AstNodes` (for non-trivial expressions), and `QueryMemoryPool`
bounds strictly intact. Add unit/integration tests covering 5,000-row × 16-column bulk `INSERT`
and verifying complex expressions inside `VALUES` still respect `Limit::AstNodes` and
`Limit::ExprDepth`.

## References

- `refs/postgres/src/backend/parser/analyze.c` (`transformValuesClause`, `check_stack_depth`)
- `refs/sqlite/src/select.c` (`SQLITE_MAX_EXPR_DEPTH`, multi-row `VALUES` bypassing compound limit)
- `refs/duckdb/src/parser/parser_options.hpp` (`max_expression_depth`)
- `refs/duckdb/src/planner/expression_binder.cpp` (`max_expression_depth`)

## Outcome

- Updated `parse_insert` and `parse_insert_value` in `crates/rizzdb-sql/src/parser.rs`:
  - Removed the redundant per-row and per-cell `bump_nodes(1)` calls that triple-counted flat
    literals in multi-row `INSERT ... VALUES`.
  - Added a direct fast path in `parse_insert_value` for flat scalar literals (`NULL`, `TRUE`,
    `FALSE`, integers, floats, strings, signed numeric literals, `DecimalText`, `DEFAULT`) and
    parameters (`$n`) terminated by `,` or `)`, keeping them bounded by `Limit::Tokens`,
    `Limit::Columns` (now enforced on every `INSERT VALUES` row), and `QueryMemoryPool` while
    routing any compound expression through `parse_expr()` under `Limit::AstNodes` and
    `Limit::ExprDepth`.
- Added `parser::tests::bulk_insert_values_flat_literals_and_limits` verifying a 5,000 × 16 bulk
  `INSERT VALUES` parses cleanly and compound expressions / wide rows still enforce
  `Limit::AstNodes` and `Limit::Columns`.


