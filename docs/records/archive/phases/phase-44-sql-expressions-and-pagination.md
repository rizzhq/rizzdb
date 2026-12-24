# Phase 44 — Practical SQL expressions (`UPDATE` arithmetic, `IN`, `LIKE`, `DISTINCT`, `OFFSET`)

- **Status:** Closed (2026-12-01; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), `S1` ("Core SQL parser, binder, executor & DDL/DML")

## Goal

Close the most common day-to-day SQL gaps for real OLTP and application workloads without adding
external dependencies:
- Arithmetic expressions in `UPDATE SET` (e.g. `UPDATE accounts SET balance = balance + $1 WHERE id = $2`, preserving the O(1) PK fast path)
- `IN (...)` / `NOT IN (...)` with exact 3-valued logic (3VL) and positional parameters
- `LIKE` / `NOT LIKE` (`%` and `_` wildcards, non-recursive O(N×M) matcher, 3VL `NULL` handling)
- `SELECT DISTINCT` (order-preserving deduplication)
- `OFFSET N` pagination alongside `LIMIT N` (including `PreparedSql` PK range fast path)

## Work items

1. **Lexer (`crates/rizzdb-query/src/sql/lexer.rs`):**
   - Add `Token::Plus` (`+`) and `Token::Slash` (`/`).
2. **`BoundExpr::Like` across the query engine (`crates/rizzdb-query/src/ast.rs`, `kernels.rs`, `join.rs`, `rewrite.rs`, `plan.rs`, `sql/binder.rs`, `tests/model/src/query.rs`):**
   - Add `BoundExpr::Like { expr, pattern, negated }` with non-recursive O(N×M) `sql_like_match` (`%`, `_`), independent DP matcher in `rizzdb-model`, strict `Text`/NULL typing, 3VL evaluation, constant folding, and `EXPLAIN` formatting.
3. **Parser (`crates/rizzdb-query/src/sql/parser.rs`):**
   - Add `distinct: bool` and `offset: Option<usize>` to `SelectStmt` (`SELECT [DISTINCT] ... [LIMIT N] [OFFSET M]`).
   - Add `SqlArithOp` (`Add`, `Sub`, `Mul`, `Div`) and `SqlUpdateExpr` for `Statement::Update` assignments (respecting `*`/`/` precedence, parentheses, and `MAX_EXPR_DEPTH`).
   - Parse `IN (...)` / `NOT IN (...)` (desugared into 3VL `Or(Eq, ...)` / `Not(...)`) and `LIKE` / `NOT LIKE` (`SqlExpr::Like`).
4. **Executor & `PreparedSql` (`crates/rizzdb-query/src/sql/mod.rs`):**
   - Evaluate `SqlUpdateExpr` in `exec_update` with checked `Int64` arithmetic (overflow and divide-by-zero return `Error::InvalidQuery`), `Float64`, and `NULL` propagation, keeping the O(1) PK fast path.
   - Apply `DISTINCT` and `OFFSET`/`LIMIT` in `exec_select` and support `OFFSET` in `PkRangeFastPath`.
   - Support positional `$N` parameters inside `SqlUpdateExpr` and `SqlExpr::Like`.
5. **Tests (`crates/rizzdb-query/tests/sql.rs`):**
   - End-to-end coverage of `UPDATE` arithmetic (with PK fast path, overflow, divide-by-zero, `NULL`), `IN`/`NOT IN` with `NULL` (3VL), `LIKE`/`NOT LIKE` (literals and `$N`), `DISTINCT`, `LIMIT`/`OFFSET`, and `PreparedSql`.

## Exit criteria

1. All 5 work items implemented (zero `unsafe`, zero new dependencies) with comprehensive tests passing.
2. All workspace checks pass (`fmt`, both `clippy` commands, `cargo xtask check-disallowed`, `doc`, `doctest`, `nextest --workspace --profile ci`, `RIZZDB_STORAGE=column`, and `scripts/check-bench-plain.py`).

## Outcome

- Shipped all 5 work items with zero `unsafe` and zero new dependencies:
  - `UPDATE SET col = expr` supports `+`, `-`, `*`, `/`, parentheses, cross-column references, `$N` parameters, `NULL` propagation, and checked `Int64` overflow / divide-by-zero errors while preserving the O(1) PK fast path.
  - `[NOT] IN (...)` desugars in the parser into exact 3VL `Or(Eq, ...)` / `Not(...)`, working with literals, `$N` parameters, and index pushdown.
  - `[NOT] LIKE` is a first-class `BoundExpr::Like` across columnar kernels, hash joins, rewrites, `EXPLAIN`, and `rizzdb-model` (with an independent DP matcher).
  - `SELECT DISTINCT` and `OFFSET N` work in `exec_select` and `PreparedSql` (including `PkRangeFastPath` with `LIMIT`/`OFFSET`).
- Local checks passed: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, `cargo test --doc --workspace`, `RIZZDB_STORAGE=column cargo nextest run -p rizzdb --profile ci`, `scripts/check-bench-plain.py`, and `cargo nextest run --workspace --profile ci` (1444/1445 + pre-existing timing-sensitive `a_failed_validation_is_validate_time_in_the_anatomy` re-verified in isolation). Local checks only; hosted CI not yet observed.
