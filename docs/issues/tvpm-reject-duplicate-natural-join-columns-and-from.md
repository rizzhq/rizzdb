---
id: ISS-tvpm
title: "Reject duplicate NATURAL JOIN columns and FROM aliases, order NATURAL star columns, and scope correlated subqueries in JOIN ON"
status: done
priority: P1
milestone: MS-0034
depends: []
created: 2026-12-14
closed: 2026-12-20
---

# ISS-tvpm — Reject duplicate NATURAL JOIN columns and FROM aliases, order NATURAL star columns, and scope correlated subqueries in JOIN ON

## Goal

Found by the MS-0032 closeout audit ([review](../reviews/2026-12-14-claude.md)); all four sit in the single binder (`crates/rizzdb-sql/src/ir.rs`).

- `NATURAL JOIN` accepts a common column that occurs twice on the right side; PostgreSQL rejects
  it as ambiguous (`push_join` checks only the left side).
- `SELECT *` over `NATURAL JOIN` / `USING` lists the common columns where they appear on the left
  instead of first, as PostgreSQL does (`BindScope::star`).
- Duplicate table names or aliases in one `FROM` (`FROM a1, a1`) are accepted; PostgreSQL raises
  `42712`.
- A correlated subquery in `JOIN ... ON` that reads the joined tables fails with "unknown column".

Done when each case matches PostgreSQL and has a regression test.

## Outcome

- Rejected duplicate common columns on the right side of `NATURAL JOIN` in `BindScope::push_join`
  (`crates/rizzdb-sql/src/ir.rs`), returning SQLSTATE `42702`.
- Tracked PostgreSQL `*` expansion order (`star_order`) in `BindScope` so `SELECT *` over
  `NATURAL JOIN` emits common columns first (in left-hand order), followed by remaining left
  columns, then remaining right columns.
- Rejected duplicate table names or aliases in a single `FROM`/`JOIN` clause in `bind_select`
  (`crates/rizzdb-sql/src/ir.rs`) and mapped `"specified more than once"` to SQLSTATE `42712` in
  `crates/rizzdb-server/src/wire.rs`.
- Supported correlated subqueries in both `INNER JOIN ... ON` (pulling correlated `ON` conjuncts
  into `WHERE` in `split_correlated`) and `LEFT JOIN ... ON` (via `Statement::CorrelatedLeftJoin`
  in `crates/rizzdb-exec/src/subquery.rs`, with query memory pool accounting and cancellation checks).
- Added unit/integration regression tests in `crates/rizzdb-query/tests/fast/sql/scope_table.rs`
  and `crates/rizzdb-server/src/wire.rs`, plus live PostgreSQL 19 differential coverage in
  `tests/pg_regress/scoping.sql`.
