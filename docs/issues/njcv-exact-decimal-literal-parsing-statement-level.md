---
id: ISS-njcv
title: "Exact DECIMAL literal parsing, statement-level transaction rollback, and reliable statement_timeout"
status: done
priority: P1
milestone: MS-0021
depends: []
created: 2026-12-11
closed: 2026-12-11
---

# ISS-njcv — Exact DECIMAL literal parsing, statement-level transaction rollback, and reliable statement_timeout

## Goal

Fix three high-impact correctness defects reported in
[2026-12-11-claude.md](../reviews/2026-12-11-claude.md):

1. **Exact `DECIMAL` literal parsing:** stop routing `DECIMAL` literals through `f64` (which
   silently corrupts values like `12345678901234.5678` into `.5680`); parse base-10 scaled `i64`
   directly in the lexer/binder.
2. **Statement-level atomicity in explicit transactions:** ensure a failing multi-row `INSERT` or
   `UPDATE` inside `BEGIN ... COMMIT` on embedded `Connection` rolls back its partial writes
   rather than committing them on a subsequent `COMMIT`. Also reject non-finite floats consistently,
   validate duplicate case-insensitive column names / duplicate `UPDATE` assignments, and fix
   non-boolean `WHERE` predicate coercion.
3. **Reliable `statement_timeout`:** sample wall-clock deadlines frequently enough inside joins,
   sorts, and scans so a short deadline cannot be overrun by 100×.

## Outcome

- **Exact `DECIMAL` literal parsing (`crates/rizzdb-sql`, `crates/rizzdb-query`):**
  - Added `Token::Decimal(String)` in `crates/rizzdb-sql/src/lexer.rs` to preserve exact base-10
    fixed-point literal text without routing through `f64`, plus `SqlArg::DecimalText(String)` and
    `SqlUpdateExpr::DecimalLiteral(String)` in `crates/rizzdb-sql/src/parser.rs`.
  - Parsed fixed-point decimal literals directly via `DataType::Decimal::parse_value` across
    `INSERT`, `UPDATE`, `ALTER TABLE ADD COLUMN ... DEFAULT`, `CAST(... AS DECIMAL(p, s))`, and
    `::DECIMAL(p, s)` (including negative and parenthesized forms), preserving all 18 digits
    (e.g., `12345678901234.5678`).
- **Statement-level atomicity in explicit transactions (`crates/rizzdb-index`, `crates/rizzdb-txn`, `crates/rizzdb-query`):**
  - Derived `Clone` on `TxnIndexes` and added `TxnSavepoint`, `Txn::savepoint`, and
    `Txn::rollback_to` (zero-allocation fast path when the write set is empty).
  - Wrapped multi-row `INSERT`, `UPDATE`, `DELETE`, and `TRUNCATE` in `exec_stmt_in_txn` with
    `savepoint`/`rollback_to` so a failing statement inside `BEGIN ... COMMIT` rolls back only its
    own partial writes while preserving earlier committed-to-txn statements.
- **SQL validation & float finiteness (`crates/rizzdb-core`, `crates/rizzdb-sql`, `crates/rizzdb-query`):**
  - Rejected non-finite floats consistently in the lexer (`1e400`), `eval_arith` (`1e308 * 10.0`),
    `INSERT`, and `UPDATE`.
  - Enforced case-insensitive column-name uniqueness in `TableDef::validate`, `TableDef::apply`,
    and `CREATE TABLE` parsing; rejected multiple `PRIMARY KEY` constraints in `CREATE TABLE` and
    duplicate target columns in `INSERT` and `UPDATE`.
  - Added `expect_bool_condition` across `expr_eval.rs` and `fts_pushdown.rs` so non-boolean
    `WHERE`, `HAVING`, and searched `CASE WHEN` predicates (e.g. `SELECT 1 WHERE 1`) return an
    error instead of silently evaluating to `false`.
- **Reliable `statement_timeout` (`crates/rizzdb-query`):**
  - Tightened `budget::check_cancel` wall-clock sampling from every 256 ticks to every 16 ticks,
    and added 64-iteration inner-loop cancellation polling across hash-join build/probe/match
    loops, cross joins, and `join/stream.rs` (`BuildTable::new`, `BuildTable::probe`, and column
    gathers).
- **Verification:** `scripts/check-closeout.py --fast` and `scripts/records.py check`.
