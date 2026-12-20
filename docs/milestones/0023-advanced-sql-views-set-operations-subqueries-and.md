---
id: MS-0023
title: "Advanced SQL: views, set operations, subqueries, and window functions"
status: planned
created: 2026-12-11
---

# MS-0023 — Advanced SQL: views, set operations, subqueries, and window functions

## Goal

Deliver the advanced analytical and relational SQL features split out of `MS-0020` so reporting,
BI, and complex application queries run natively on RizzDB with differential verification against
PostgreSQL and SQLite:

- `RIGHT` and `FULL` outer joins and correlated scalar/`EXISTS` subqueries (`ISS-xwph`);
- Persisted `VIEW` definitions, set operations (`UNION` / `INTERSECT` / `EXCEPT`), and
  `WITH RECURSIVE` CTEs (`ISS-hxbe`);
- SQL window functions (`OVER`, `PARTITION BY`, `ORDER BY`, row/range frames) (`ISS-tqcm`);
- `array_agg(... ORDER BY ...)` and `unnest` / `generate_subscripts` SRFs for full ORM reflection
  (`ISS-bkqg`);
- PostgreSQL sequences (`SERIAL` / `BIGSERIAL` / `IDENTITY`), `UUID`, `TIMESTAMPTZ`,
  `COPY TO STDOUT`, and `CREATE SCHEMA` (`ISS-6bgk`).

Exit criteria and a protocol are set with the user before the milestone becomes active.
