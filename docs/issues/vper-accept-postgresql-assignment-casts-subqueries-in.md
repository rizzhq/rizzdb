---
id: ISS-vper
title: "Accept PostgreSQL assignment casts, subqueries in VALUES/SET/RETURNING, and typed ARRAY(SELECT ...)"
status: planned
priority: P2
milestone: MS-0034
depends: []
created: 2026-12-14
---

# ISS-vper — Accept PostgreSQL assignment casts, subqueries in VALUES/SET/RETURNING, and typed ARRAY(SELECT ...)

## Goal

Found by the MS-0032 closeout audit ([review](../reviews/2026-12-14-claude.md)) (SQL domain). Smaller PostgreSQL-dialect gaps:

- `INSERT` of a numeric literal into an integer column, or an integer into a text column, is
  rejected; PostgreSQL applies an assignment cast.
- Subqueries in `VALUES`, `UPDATE ... SET` and `RETURNING` are rejected.
- `LIMIT 1.5` is rejected (PostgreSQL rounds).
- `ARRAY(SELECT int_col)` is typed as a text array.
- `-0.0::float8` prints `0` (PostgreSQL prints `-0`).

Done when each matches PostgreSQL or is listed as a documented difference.
