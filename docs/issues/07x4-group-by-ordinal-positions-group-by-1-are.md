---
id: ISS-07x4
title: "GROUP BY ordinal positions (GROUP BY 1) are rejected"
status: done
priority: P2
milestone: MS-0034
depends: []
created: 2026-12-14
closed: 2026-12-20
---

# ISS-07x4 — GROUP BY ordinal positions (GROUP BY 1) are rejected

## Goal

`GROUP BY` with an output position fails, whether the item is a column or an expression:

```sql
SELECT cat, COUNT(*) FROM docs GROUP BY 1;
-- invalid query: column "cat" must appear in GROUP BY
SELECT cat % 5, COUNT(*) FROM docs GROUP BY 1;
-- invalid query: column "cat" must appear in GROUP BY
```

The binder reads the integer literal as a constant grouping key instead of a reference to the
first output column. PostgreSQL, DuckDB and SQLite all accept output positions in `GROUP BY`
(as `ORDER BY` does here already). The failure is the same at 046e439, so it is not a
regression from MS-0032.

When this issue closes, an integer literal `n` in `GROUP BY` names output column `n` (an error
when out of range), in the one binder, for plain and computed items alike.

## Outcome

Verified that `GROUP BY` output-column ordinals (`group_by_ordinal` in
`crates/rizzdb-sql/src/grouping.rs`) already resolve plain columns and computed expressions in
`rizzdb-sql` / `rizzdb-exec`, and aligned the wire error SQLSTATEs with PostgreSQL 19:

- Mapped `GROUP BY position` / `ORDER BY position` out-of-range errors to SQLSTATE `42P10` and
  `aggregate functions are not allowed in GROUP BY` to `42803` in `crates/rizzdb-server/src/wire.rs`
  with unit tests.
- Added live PostgreSQL 19 differential coverage for plain/computed `GROUP BY 1` ordinals and
  `GROUP BY 0` / `GROUP BY 5` (`42P10`) / aggregate-ordinal (`42803`) errors to
  `tests/pg_regress/select_having.sql` (102/0 across `row` and `column`).
- Gate: `scripts/check-closeout.py --pre-push`.
