---
id: ISS-0073
title: "SQL aggregates over expressions, and IF NOT EXISTS"
status: done
priority: P3
milestone: MS-0007
depends: []
created: 2026-12-04
closed: 2026-12-06
---

# ISS-0073 — SQL aggregates over expressions, and IF NOT EXISTS

## Goal

Two SQL gaps met when the demo e-shop was written (Phase 52): an aggregate takes a column
reference only (`SUM(col)`, `AVG(col)`; the parser calls `parse_col_ref`), so
`SUM(qty * unit_price_cents)` needs a derived column or a subquery; and there is no
`CREATE TABLE IF NOT EXISTS` / `CREATE INDEX IF NOT EXISTS`, so an application's idempotent
start has to inspect the catalog first. PostgreSQL clients and ORMs (MS-0007) emit both.

When the issue closes, an aggregate takes any scalar expression of the row, and both
`CREATE` statements accept `IF NOT EXISTS`.

From the suggestion box (2026-12-01).

## Outcome

- Added `IF NOT EXISTS` support to `CREATE TABLE` and `CREATE [UNIQUE | FULLTEXT] INDEX`
  (ordered, unique, bitmap, and fulltext) in `crates/rizzdb-query/src/sql/parser.rs` and
  `crates/rizzdb-query/src/sql/mod.rs`, suppressing `Error::TableExists` atomically when set.
- Generalized `SqlExpr::Agg` from a column reference to an arbitrary `Option<Box<SqlExpr>>`
  scalar expression across the parser, parameter substitution, subquery rewriter, binder, and
  expression evaluator (`crates/rizzdb-query/src/sql/expr_eval.rs`), while preserving the
  existing vectorized `Aggregator` fast path for plain column aggregates and `COUNT(*)`.
- Added support for `SUM`, `AVG`, `MIN`, `MAX`, `COUNT`, and `DISTINCT` aggregates over scalar
  expressions (including `GROUP BY`, `HAVING` over expressions and `SELECT` aliases, computed
  `WHERE`, prepared parameters, empty-table semantics, and nested-aggregate rejection).
- Verified with `rizzdb-query` (155/155 tests including `create_table_and_index_if_not_exists`
  and `aggregates_over_scalar_expressions`), `clippy` (`--all-targets` and `--lib --bins`),
  `cargo doc -D warnings`, and `cargo xtask check-disallowed` (`HISTORY_REFS = 3381`).
