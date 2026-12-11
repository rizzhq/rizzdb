---
id: ISS-ts8q
title: "Expressions and types: DECIMAL arithmetic, numeric coercion, operators, and core scalar/date functions"
status: planned
priority: P1
milestone: MS-0020
depends: []
created: 2026-12-11
---

# ISS-ts8q — Expressions and types: DECIMAL arithmetic, numeric coercion, operators, and core scalar/date functions

## Goal

The 2026-12-11 review found that only ~55–60% of ordinary SQL statements succeed against RizzDB.
Close the highest-frequency expression, type-coercion, and scalar/date function gaps hit by real
applications and ORMs (DML/DDL breadth is split into `ISS-fwmy`; `RIGHT`/`FULL` outer joins and
correlated/`EXISTS` subqueries are split into `ISS-xwph`):

- `DECIMAL` arithmetic (`+`, `-`, `*`, `/`) with exact scale/precision rules;
- Implicit `INT`↔`FLOAT`/`DECIMAL` numeric coercion (e.g., `float_col > 0`, mixed arithmetic and
  comparisons);
- String concatenation (`||`), modulo (`%`), `ROUND`, and core date/time functions
  (`CURRENT_TIMESTAMP`, `DATE_TRUNC`, `EXTRACT`).
