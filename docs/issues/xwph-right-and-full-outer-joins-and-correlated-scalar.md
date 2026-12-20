---
id: ISS-xwph
title: "RIGHT and FULL outer joins and correlated scalar/EXISTS subqueries"
status: done
priority: P1
milestone: MS-0023
depends: []
split-from: ISS-ts8q
created: 2026-12-11
closed: 2026-12-20
---

# ISS-xwph — RIGHT and FULL outer joins and correlated scalar/EXISTS subqueries

## Goal

Extend relational query execution beyond `INNER` / `LEFT` joins and uncorrelated `IN` subqueries
(split from `ISS-ts8q` into `MS-0023`):

- `RIGHT [OUTER] JOIN` and `FULL [OUTER] JOIN` in `rizzdb-sql` and `rizzdb-query` across row and
  column storage;
- Correlated scalar subqueries in `SELECT`/`WHERE`/`HAVING` and correlated `EXISTS` / `NOT EXISTS`
  subqueries (with decorrelation where applicable);
- Differential verification against PostgreSQL/SQLite across NULL keys, empty sides, and multi-row
  matches.

## Outcome

- Added `JoinKind::Right` and `JoinKind::Full` parsing (`RIGHT [OUTER] JOIN`, `FULL [OUTER] JOIN`,
  `NATURAL RIGHT/FULL JOIN` with `COALESCE` common-column resolution in `BindScope::close_join`)
  in `crates/rizzdb-sql/src/{parser.rs,ir.rs}`.
- Implemented `RIGHT` and `FULL` outer join execution across in-memory multi-way hash joins
  (`Joined::advance` left-to-right unmatched build flushing, guarded `WHERE`/`ON` pushdown and
  `DriveLeft`/`window` restrictions) as well as spilling Grace hash joins and skewed/non-equi
  chunked BNL (`GraceJoinStep`, `SpilledJoinState`, `ChunkedBnlPart` with `null_build` spill files,
  unmatched-build partitions, and metered build-side matched bitsets) in `crates/rizzdb-exec/src/join.rs`.
- Extended correlated subquery planning in `crates/rizzdb-exec/src/subquery.rs` to support combined
  correlated `WHERE` + `GROUP BY` + correlated `HAVING`/`SELECT` subqueries and arbitrary
  expressions mixing aggregates, grouped columns, and correlated scalar/`EXISTS` subqueries in
  `SELECT`, `HAVING`, and `ORDER BY`.
- Added unit tests in `crates/rizzdb-exec/src/tests.rs` and spilling Grace/BNL `RIGHT`/`FULL` join
  tests in `crates/rizzdb-query/tests/fast/sql/spill.rs`.
- Expanded live PostgreSQL 19.0 differential suites (`tests/pg_regress/join.sql`,
  `tests/pg_regress/subselect.sql`, and `tests/pg_regress/tpch_tiny.sql` enabling TPC-H Q2, Q4,
  Q11, Q17, Q20, Q21, Q22): verified 538 passed / 0 failed across both `row` and `column` storage.

