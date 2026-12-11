---
id: ISS-ts8q
title: "Ordinary SQL breadth: INSERT SELECT, DEFAULT/CHECK, DECIMAL arithmetic, coercion, and scalar/date functions"
status: planned
priority: P1
milestone: MS-0020
depends: []
created: 2026-12-11
---

# ISS-ts8q — Ordinary SQL breadth: INSERT SELECT, DEFAULT/CHECK, DECIMAL arithmetic, coercion, and scalar/date functions

## Goal

The 2026-12-11 review found that only ~55–60% of ordinary SQL statements succeed against RizzDB.
Close the highest-frequency gaps hit by real applications and ORMs:

- `INSERT INTO ... SELECT ...`, arbitrary expressions in `VALUES (...)`, `RIGHT` / `FULL` outer
  joins, and correlated scalar/`EXISTS` subqueries;
- Column `DEFAULT` expressions and `CHECK (...)` constraints in DDL;
- `DECIMAL` arithmetic (`+`, `-`, `*`, `/`), implicit `INT`↔`FLOAT`/`DECIMAL` numeric coercion
  (e.g., `float_col > 0`), string concatenation (`||`), modulo (`%`), `ROUND`, and core date/time
  functions (`CURRENT_TIMESTAMP`, `DATE_TRUNC`, `EXTRACT`);
- Standard SQL transaction statements (`BEGIN`, `COMMIT`, `ROLLBACK`) supported uniformly across
  embedded SQL and `rizzdb-server`.
