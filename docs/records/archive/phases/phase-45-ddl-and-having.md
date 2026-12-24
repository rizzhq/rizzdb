# Phase 45 — SQL DDL completeness (`DROP TABLE`, `ALTER TABLE`, `TRUNCATE`) & `HAVING`

- **Status:** Closed (2026-12-01; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), `S1` ("Core SQL parser, binder, executor & DDL/DML")

## Goal

Complete the core SQL DDL surface and post-aggregation filtering (`HAVING`) without external
dependencies:
- Durable, MVCC-safe `DROP TABLE [IF EXISTS] <table>` (with table name reuse after drop)
- `ALTER TABLE <table> ADD COLUMN <col_def> [DEFAULT <lit>]`, `DROP COLUMN <col>`, and
  `RENAME COLUMN <old> TO <new>` wired to `Engine`'s existing schema-evolution DDL
- `TRUNCATE [TABLE] <table>` (transactional full-table row removal)
- `HAVING <expr>` on grouped `SELECT` queries (supporting aggregate predicates like
  `COUNT(*) > 1`, `SUM(v) >= 10`, `AVG(v)`, `MIN(v)`, `MAX(v)`, grouped columns, 3VL
  `AND`/`OR`/`NOT`, `IS [NOT] NULL`, `[NOT] IN`, `[NOT] LIKE`, and `$N` parameters)

## Work items

1. **Durable `DropTable` in `rizzdb-log` & `rizzdb-txn`:**
   - Add `CatalogChange::DropTable { table: TableId }` (WAL tag `9`) in `rizzdb-log` (`record.rs`,
     `codec.rs`, `meta.rs`, `state.rs`).
   - Add `Lifecycle::DropTable(TableId)` and `Engine::drop_table(table: TableId)` in `rizzdb-txn`
     (`catalog.rs`, `ddl.rs`, `open.rs`), auto-dropping live indexes and allowing table names to
     be reused after drop while preserving older MVCC snapshots.
2. **SQL Parser (`crates/rizzdb-query/src/sql/parser.rs`):**
   - Add `Statement::DropTable { name, if_exists }`, `Statement::AlterTable { table, op }`
     (`AddColumn`, `DropColumn`, `RenameColumn`), and `Statement::Truncate { table }`.
   - Add `SqlExpr::Agg { func, col }` and `SelectStmt::having: Option<SqlExpr>`.
3. **SQL Binder, Planner & Executor (`crates/rizzdb-query/src/sql/binder.rs`, `mod.rs`, `plan.rs`, `join.rs`):**
   - Execute `DropTable`, `AlterTable`, and `Truncate` (supporting transactional rollback for `TRUNCATE`).
   - Bind `HAVING` as a native `LogicalPlan::Filter` above `LogicalPlan::Aggregate` (supporting
     aggregates in or out of `SELECT`, grouped columns, `SELECT` aliases, and `$N` parameters),
     route post-aggregate filters in `plan_logical` to `execute_logical`, and fix empty
     `TableScan` projection in `execute_logical` for `COUNT(*)` queries.
4. **Tests (`crates/rizzdb-query/tests/sql.rs`, `crates/rizzdb-log/src/codec.rs`):**
   - End-to-end tests for `DROP TABLE [IF EXISTS]` (MVCC snapshot isolation, name reuse, reopen
     durability), `ALTER TABLE ADD/RENAME/DROP COLUMN`, `TRUNCATE [TABLE]`, `HAVING`, and WAL
     tag `9` golden bytes.

## Exit criteria

1. All 4 work items implemented (zero `unsafe`, zero new dependencies) with comprehensive tests.
2. Workspace checks pass (`fmt`, both `clippy` commands, `cargo xtask check-disallowed`, `doc`,
   `doctest`, targeted crate tests, `RIZZDB_STORAGE=column`, and `scripts/check-bench-plain.py`).

## Outcome

- Shipped all 4 work items with zero `unsafe` and zero new dependencies:
  - Durable `CatalogChange::DropTable` (WAL tag `9`) + `Engine::drop_table` with MVCC snapshot
    preservation, automatic index cleanup, and table-name reuse across reopen.
  - `DROP TABLE [IF EXISTS]`, `ALTER TABLE ADD/DROP/RENAME COLUMN`, and transactional `TRUNCATE`.
  - Native `HAVING` via `LogicalPlan::Filter` above `LogicalPlan::Aggregate` (supporting hidden
    aggregates, `SELECT` aliases, ungrouped aggregates, and `$N` parameters).
- Local checks passed: `cargo fmt --all --check`, both `cargo clippy` commands (`-D warnings`),
  `cargo xtask check-disallowed`, `cargo doc --workspace --no-deps`, `cargo test --doc`,
  `rizzdb-log` / `rizzdb-query` / `rizzdb` CI test suites, `RIZZDB_STORAGE=column`, and
  `scripts/check-bench-plain.py`. Local checks only; hosted CI not yet observed.
