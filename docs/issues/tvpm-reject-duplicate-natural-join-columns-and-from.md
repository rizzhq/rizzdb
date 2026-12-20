---
id: ISS-tvpm
title: "Reject duplicate NATURAL JOIN columns and FROM aliases, order NATURAL star columns, and scope correlated subqueries in JOIN ON"
status: planned
priority: P1
milestone: MS-0034
depends: []
created: 2026-12-14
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
