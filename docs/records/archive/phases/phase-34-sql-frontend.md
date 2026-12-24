# Phase 34 — SQL frontend (lexer, parser, binder, and executor)

- **Status:** Closed (2026-11-30; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), Section 3 ("SQL Frontend")

## Goal

Add a zero-dependency SQL frontend (`rizzdb_query::sql`) compiling SQL text into RizzDB's typed [`LogicalPlan`](../../../crates/rizzdb-query/src/logical.rs) and executing `SELECT` (including multi-way joins, grouping, aggregates, ordering, limits, `EXPLAIN`, `EXPLAIN LOGICAL`), DML (`INSERT`, `UPDATE`, `DELETE`), and DDL (`CREATE TABLE`, `CREATE [UNIQUE] INDEX`, `DROP INDEX`).

This phase changes no concurrency, durability or recovery code (no independent review required under [development-process.md](../../development-process.md)).

## Design decisions

1. **Own recursive-descent parser (no new crate dependency):** keeps the workspace dependency-light, matches `rizzdb-core`'s exact ADR-0010/ADR-0026 typing (`INT`/`BIGINT`, `DOUBLE`/`FLOAT`, `BOOL`, `TEXT`, `JSON`, `DECIMAL(p, s)`, `DATE`, `TIMESTAMP`), and caps expression recursion depth at `MAX_EXPR_DEPTH = 64` (returning `Error::InvalidQuery` on deeper nesting).
2. **Typed literals:** `DECIMAL '12.50'`, `DATE '2024-10-04'`, `TIMESTAMP '2024-10-04T12:00:00'`, `JSON '{"a":1}'`, plus standard integer, float, string (`'...'` with `''`), `TRUE`/`FALSE`, and `NULL` literals.
3. **Execution entry points:**
   - `execute_sql_query(reader: &impl Reader, sql: &str) -> Result<ResultSet>` for read-only `SELECT`
   - `execute_sql_in_txn(txn: &mut Txn<'_>, sql: &str) -> Result<SqlResult>` for `SELECT`, `EXPLAIN`, `INSERT`, `UPDATE`, `DELETE` inside a caller-managed transaction
   - `execute_sql(engine: &Engine, sql: &str) -> Result<SqlResult>` for standalone statements including DDL (`CREATE TABLE`, `CREATE [UNIQUE] INDEX`, `DROP INDEX`)

## Exit criteria

1. **Lexer & parser (`sql/lexer.rs`, `sql/parser.rs`):** parses `SELECT`, `EXPLAIN [LOGICAL]`, `INSERT`, `UPDATE`, `DELETE`, `CREATE TABLE`, `CREATE [UNIQUE] INDEX`, `DROP INDEX`; enforces `MAX_EXPR_DEPTH = 64`.
2. **Binder (`sql/binder.rs`):** binds `SELECT` (table aliases, qualified `t.col`, `SELECT *`, `INNER`/`LEFT [OUTER]`/`LEFT SEMI`/`LEFT ANTI` joins, `WHERE`, `GROUP BY`, `COUNT(*)`/`COUNT`/`SUM`/`AVG`/`MIN`/`MAX`, `ORDER BY` by column or alias, `LIMIT`) to `LogicalPlan` with strict ADR-0010/ADR-0026 typing.
3. **Executor (`sql/mod.rs`):** executes single-table `SELECT` through the optimized physical planner (`plan` + `run`) and join queries through `execute_logical`, plus DML/DDL against `Engine` / `Txn`.
4. **Verification (`tests/sql.rs`):** `sqllogictest`-style corpus covering DDL, DML, transactions, 3VL predicates, all 5 aggregates, all 4 join kinds, 3-way e-shop analytical SQL queries, recursion-depth rejection, type/ambiguity errors, and differential checks against `rizzdb-model`.
5. **No regression:** all workspace per-push checks, release differentials, `RIZZDB_STORAGE=column` tests, and `scripts/check-bench-plain.py` pass.

## Outcome (2026-11-30, local checks only)

All five exit criteria met:

1. **Lexer & parser (`crates/rizzdb-query/src/sql/lexer.rs`, `parser.rs`):** zero-dependency SQL tokenizer and recursive-descent parser for `SELECT`, `EXPLAIN [LOGICAL]`, `INSERT`, `UPDATE`, `DELETE`, `CREATE TABLE`, `CREATE [UNIQUE] INDEX [USING BITMAP|ORDERED]`, and `DROP INDEX`, with `MAX_EXPR_DEPTH = 64` recursion guard and `DataType::from_sql_name` / `parse_value` dispatch in `rizzdb-core/src/types.rs` (ADR-0026).
2. **Binder (`crates/rizzdb-query/src/sql/binder.rs`):** lowers `SelectStmt` to `LogicalPlan` with table aliases, qualified `t.col`, `SELECT *`, `INNER`/`LEFT [OUTER]`/`LEFT SEMI`/`LEFT ANTI` joins, `WHERE`, `GROUP BY`, `COUNT`/`SUM`/`AVG`/`MIN`/`MAX`, `ORDER BY` by column or alias, `LIMIT`, and strict ADR-0010/ADR-0026 typing.
3. **Executor (`crates/rizzdb-query/src/sql/mod.rs`):** `execute_sql_query`, `execute_sql_in_txn`, and `execute_sql` route single-table `SELECT` through the physical planner and join queries through `execute_logical`.
4. **Verification (`crates/rizzdb-query/tests/sql.rs`):** `sqllogictest`-style corpus passes for DDL, DML, transactions, typed literals, 3-way e-shop SQL joins, all 4 join kinds, recursion-depth and type/ambiguity guards, and `rizzdb-model` differentials.
5. **Checks (local checks only):** `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, `cargo test --doc --workspace`, `cargo nextest run -p rizzdb-query --profile ci` (92/92), `cargo nextest run -p rizzdb-query --release --profile differentials`, `RIZZDB_STORAGE=column cargo nextest run -p rizzdb-query --profile ci` (92/92), and `scripts/check-bench-plain.py` (11/11) all passed.
