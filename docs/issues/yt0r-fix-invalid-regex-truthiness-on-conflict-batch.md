---
id: ISS-yt0r
title: "Fix invalid regex truthiness and core PostgreSQL scalar operator gaps"
status: planned
priority: P1
milestone: MS-0026
depends: []
created: 2026-12-11
---

# ISS-yt0r — Fix invalid regex truthiness and core PostgreSQL scalar operator gaps

## Goal

Curated `pg_regress`-style differential testing against PostgreSQL 16 surfaced a silent SQL
correctness bug in POSIX regex evaluation plus a small cluster of high-frequency PostgreSQL
operator/function gaps:

1. **Invalid POSIX regex silently evaluates to `TRUE` instead of failing with `2201B`:**
   - `SELECT 'abc' ~ '[unclosed'` returns `[(True,)]` in RizzDB vs. PostgreSQL error
     `2201B: invalid regular expression: brackets [] not balanced`.
   - `pg_regex_match` in `crates/rizzdb-query/src/sql/expr_eval.rs` returns `bool` rather than
     `Result<bool>` and silently swallows syntax errors (unclosed `[` or `(`, stray quantifiers,
     trailing `\`), corrupting `WHERE` predicates instead of reporting an error.
2. **Core PostgreSQL scalar/operator gaps found in `pg_regress` (`boolean.sql`, `strings.sql`,
   `json.sql`):**
   - `IS DISTINCT FROM` / `IS NOT DISTINCT FROM` fails to parse
     (`expected NULL, TRUE, or FALSE after IS, found Some(Ident("DISTINCT"))`).
   - JSON array integer indexing `-> <int>` / `->> <int>` (e.g. `'[10,20,30]'::json ->> 1`,
     `'[10,20,30]'::json -> 5`) fails with `JSON_TEXT path argument must be Text, found Some(Int64)`.
   - `LTRIM(s [, chars])`, `RTRIM(s [, chars])`, and SQL-standard `POSITION(sub IN str)` are
     missing / rejected by the parser.

*(Note: `INSERT ... ON CONFLICT DO UPDATE` duplicate-row `SQLSTATE 21000` cardinality enforcement
also observed in the same probe is tracked separately as P0 in `ISS-taen`.)*

When this issue closes:

- `pg_regex_match` validates regex syntax and propagates a typed error mapped to PostgreSQL
  `SQLSTATE 2201B` on malformed patterns (unbalanced `[]`/`()`, invalid ranges/escapes, bare
  quantifiers).
- `IS [NOT] DISTINCT FROM`, JSON integer array indexing (`->`/`->>` with `Int64` index, returning
  SQL `NULL` when out of bounds or on non-arrays, matching PostgreSQL), `LTRIM`, `RTRIM`, and
  `POSITION(sub IN str)` match PostgreSQL 16 across `row` and `column` storage.
- Fast SQL and differential regression tests cover every case above.
