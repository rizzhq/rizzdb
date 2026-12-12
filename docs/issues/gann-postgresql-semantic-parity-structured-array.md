---
id: ISS-gann
title: "PostgreSQL semantic parity: structured ARRAY values, DECIMAL exponent literals, JSON/bytea literals, and scalar edge cases"
status: planned
priority: P1
milestone: MS-0028
depends: [ISS-6v2t]
created: 2026-12-12
---

# ISS-gann — PostgreSQL semantic parity: structured ARRAY values, DECIMAL exponent literals, JSON/bytea literals, and scalar edge cases

## Goal

Finding 15 of the [2026-12-12-claude review](../reviews/2026-12-12-claude.md). Close the
undocumented PostgreSQL semantic discrepancies exposed by `sql_diff.py` / `semantics.sql` /
`audit2.sql`:

- **Structured `ARRAY` values:** Replace comma-joined text encoding of SQL arrays with structured
  elements supporting commas, quotes, and `NULL`s accurately across indexing (`(ARRAY['a,b','c'])[1]`),
  `ANY`/`ALL` three-valued logic (`2 <> ALL('{1,NULL}')` → `NULL`), and PostgreSQL array literal
  parsing/formatting.
- **Numeric & literal semantics:** Parse scientific-notation literals (`1e-1`) as exact `NUMERIC`
  like PostgreSQL, accept untyped string literals for `json` and `bytea` columns, preserve JSON
  number precision/formatting, support `'NaN'`/`'Infinity'`/`'-Infinity'` for `float8` (or match
  PG rules consistently), match `round(float8)` ties-to-even, widen `SUM(int)` to `numeric` on
  `i64` overflow, and align `timestamp::text` formatting (` ` separator instead of `T`).
- **Query edge cases:** Align `SELECT DISTINCT ... ORDER BY` validation, `GROUP BY` output alias,
  `SELECT t.*` from derived tables, and short `INSERT INTO t VALUES (...)` column-default padding.
