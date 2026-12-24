# Phase 46 — `CASE WHEN`, `BETWEEN`, `SELECT` arithmetic & scalar functions

- **Status:** Closed (2026-12-01; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), `S1` ("Core SQL parser, binder, executor & DDL/DML")

## Goal

Add expressive SQL projections and scalar predicates without external dependencies:
- `[NOT] BETWEEN a AND b` (3VL desugar with index pushdown)
- Arithmetic (`+`, `-`, `*`, `/`, unary `-`) in `SELECT`, `WHERE`, and `HAVING`
- Searched and simple `CASE [expr] WHEN ... THEN ... [ELSE ...] END`
- Core scalar functions: `COALESCE`, `NULLIF`, `ABS`, `LOWER`, `UPPER`, `LENGTH`, `TRIM`, `SUBSTR`
- `SELECT` without `FROM` (constant / expression evaluation)

## Work items

1. **Parser (`crates/rizzdb-query/src/sql/parser.rs`):**
   - Make `SelectStmt::from: Option<TableRef>` to support `SELECT <exprs>` without `FROM`.
   - Extend `SqlExpr` with `BinOp`, `Neg`, `Case`, and `Func`, and parse arithmetic precedence
     (`*`/`/` > `+`/`-` > comparisons/`BETWEEN`/`IN`/`LIKE` > `NOT` > `AND` > `OR`).
   - Parse `[NOT] BETWEEN low AND high` (desugared into 3VL `>= AND <=` / `NOT (...)`).
   - Add `SelectItem::Expr { expr, alias }` so `SELECT` lists accept arbitrary expressions
     (including expressions over columns and aggregates).
2. **Expression Evaluator (`crates/rizzdb-query/src/sql/expr_eval.rs`):**
   - Implement checked, 3VL row-level evaluation for `SqlExpr` (`BinOp`, `Neg`, `Case`, `Func`,
     `Cmp`, `And`, `Or`, `Not`, `IsNull`, `Like`, `Column`, `Agg`, `Literal`), with strict type
     errors, checked `Int64` overflow/divide-by-zero → `Error::InvalidQuery`, and `NULL` propagation.
3. **Executor & `PreparedSql` (`crates/rizzdb-query/src/sql/mod.rs`, `binder.rs`):**
   - Keep the existing zero-overhead `LogicalPlan` / `PreparedSql` fast paths for plain queries.
   - Route `SELECT` without `FROM`, `SELECT` with `SelectItem::Expr`, or `WHERE`/`HAVING` with
     computed expressions through the expression projection / post-filter pipeline (supporting
     `GROUP BY`, `HAVING`, `ORDER BY` on aliases, `DISTINCT`, `LIMIT`, `OFFSET`, and `$N` params).
4. **Tests (`crates/rizzdb-query/tests/sql.rs`):**
   - End-to-end tests for `BETWEEN`/`NOT BETWEEN`, `SELECT` without `FROM`, `CASE WHEN` (searched
     and simple, `NULL`, `ELSE`), `SELECT` arithmetic (including over aggregates), `WHERE`
     arithmetic/`CASE`, scalar functions (`COALESCE`, `NULLIF`, `ABS`, `LOWER`, `UPPER`, `LENGTH`,
     `TRIM`, `SUBSTR`), and `$N` parameters.

## Exit criteria

1. All 4 work items implemented (zero `unsafe`, zero new dependencies) with comprehensive tests.
2. Workspace checks pass (`fmt`, both `clippy` commands, `cargo xtask check-disallowed`, `doc`,
   `doctest`, `rizzdb-query` & `rizzdb` CI tests, `RIZZDB_STORAGE=column`, and
   `scripts/check-bench-plain.py`).

## Outcome

- Shipped all 4 work items with zero `unsafe` and zero new dependencies:
  - `[NOT] BETWEEN a AND b` desugared into exact 3VL range predicates with index pushdown.
  - `SELECT` without `FROM`, `SelectItem::Expr`, checked `+`/`-`/`*`/`/` and unary `-` in
    `SELECT`/`WHERE`/`HAVING`, searched and simple `CASE WHEN ... THEN ... [ELSE ...] END`,
    and scalar functions (`COALESCE`, `NULLIF`, `ABS`, `LOWER`, `UPPER`, `LENGTH`, `TRIM`,
    `SUBSTR`/`SUBSTRING`), all supporting `$N` parameters via `PreparedSql`.
- Local checks passed: `cargo fmt --all --check`, both `cargo clippy` commands (`-D warnings`),
  `cargo xtask check-disallowed`, `cargo doc --workspace --no-deps`, `cargo test --doc`,
  `rizzdb-query` + `rizzdb` CI tests (103/103), `RIZZDB_STORAGE=column`, and
  `scripts/check-bench-plain.py`. Local checks only; hosted CI not yet observed.
