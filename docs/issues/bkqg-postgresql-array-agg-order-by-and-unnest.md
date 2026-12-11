---
id: ISS-bkqg
title: "PostgreSQL array_agg ORDER BY and unnest/generate_subscripts SRFs for ORM reflection"
status: planned
priority: P2
milestone: MS-0023
depends: []
created: 2026-12-11
---

# ISS-bkqg — PostgreSQL array_agg ORDER BY and unnest/generate_subscripts SRFs for ORM reflection

## Goal

During real-world SQLAlchemy 2.x verification in `ISS-gfb5`, `inspect(engine)` succeeded on
`get_schema_names()`, `get_table_names()`, `get_columns()`, `get_check_constraints()`, and
`get_foreign_keys()`, while three PostgreSQL dialect reflection methods had to be skipped:

- `get_pk_constraint(table)`
- `get_unique_constraints(table)`
- `get_indexes(table)`

SQLAlchemy's PostgreSQL reflection queries for these three methods rely on:

- Ordered-set / intra-aggregate sorting (`array_agg(expr ORDER BY ...)`),
- PostgreSQL array values and array-returning / set-returning functions `unnest(array)` and
  `generate_subscripts(array, dim)`.

Add support for `array_agg(... ORDER BY ...)` and the `unnest` / `generate_subscripts` SRFs over
PostgreSQL catalog arrays (`pg_index.indkey`, `pg_constraint.conkey`) so all SQLAlchemy
`inspect(engine)` reflection methods pass unskipped against `rizzdb-server` (and re-enable those
three checks in `scripts/verify-orm-compat.py`).
