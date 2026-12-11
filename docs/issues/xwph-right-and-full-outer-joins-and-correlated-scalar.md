---
id: ISS-xwph
title: "RIGHT and FULL outer joins and correlated scalar/EXISTS subqueries"
status: planned
priority: P1
milestone: MS-0023
depends: []
split-from: ISS-ts8q
created: 2026-12-11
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
