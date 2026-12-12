---
id: ISS-j1x4
title: "Silent wrong results: PK-range fast path ignores ORDER BY alias, correlated subquery captures inner column, UNION dedups before type unification"
status: planned
priority: P1
milestone: MS-0028
depends: []
created: 2026-12-12
---

# ISS-j1x4 — Silent wrong results: PK-range fast path ignores ORDER BY alias, correlated subquery captures inner column, UNION dedups before type unification

## Goal

Finding 7 of the [2026-12-12-claude review](../reviews/2026-12-12-claude.md). Four confirmed shapes return wrong rows without an error (PostgreSQL 16
results in brackets); reproducer `docs/reviews/2026-12-12-claude/audit2.sql` via `sql_diff.py`:

- **PK-range fast path vs output alias** (`analyze_pk_range`, `crates/rizzdb-query/src/sql/mod.rs`):
  with `t(id PK, v)` = (1,30),(2,20),(3,10), `SELECT v AS id FROM t WHERE id >= 1 ORDER BY id LIMIT 1`
  returns 30 [10]; with `AND id < 3 ... LIMIT 1 OFFSET 1` it returns 20 [30]. The fast path orders by
  the key column although `ORDER BY id` names the output alias.
- **Correlated subquery column capture** (`crates/rizzdb-query/src/sql/subquery.rs`): with `co(id)` = (5),
  `SELECT (SELECT count(*) FROM (SELECT 1 AS id) d WHERE id = 1) FROM co` returns 0 [1]; the inner
  derived-table column `id` is replaced by the outer row's `id`.
- **UNION dedup before type unification:** `SELECT 1 UNION SELECT 1.0` and
  `SELECT 1.0 UNION SELECT 1.00` return two identical rows [one].

A fourth, found by the same probe: **`bytea` hex literals are stored as their text.**
`INSERT INTO t (b) VALUES ('\xdead00ff'::bytea)` stores the 10 bytes `\xdead00ff` instead of
the 4 bytes `de ad 00 ff` (`octet_length` 10 [4]); the same value sent as a bound parameter is
stored correctly, so literal and parameter writes of one value do not compare equal.

When this closes, all four match PostgreSQL and each has a regression case in the differential
suites (`tests/pg_regress` or SLT) on row and column storage.
