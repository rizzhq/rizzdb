---
id: ISS-gann
title: "PostgreSQL semantic parity: structured ARRAY values, DECIMAL exponent literals, JSON/bytea literals, and scalar edge cases"
status: done
priority: P1
milestone: MS-0028
depends: [ISS-6v2t]
created: 2026-12-12
adrs: [ADR-0058]
closed: 2026-12-13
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

## Outcome

Closed all PostgreSQL semantic parity gaps across structured arrays, numeric/JSON/float8 types,
and query/DML edge cases (documented in `ADR-0058` amendment):

- **Structured PostgreSQL `ARRAY`s & 3VL:** Implemented canonical PostgreSQL `{...}` array element
  formatting (`format_pg_array_element`) and state-machine parsing (`parse_pg_array`) in
  `crates/rizzdb-query/src/sql/expr_eval.rs`, preserving commas, quotes, backslashes, braces, empty
  strings, and SQL `NULL` vs quoted `"NULL"` across `ARRAY[...]`, indexing (`[1]`),
  `ARRAY_TO_STRING` (including optional 3rd `null_string` argument), and generalized all six
  quantified comparison operators (`=`, `<>`, `<`, `<=`, `>`, `>=` with `ANY`/`SOME`/`ALL`) to
  typed three-valued logic (`PG_CMP_ANY_ARRAY`/`PG_CMP_ALL_ARRAY`).
- **Exact `NUMERIC`, JSON precision, `float8` specials, `timestamp` text, and `SUM` widening:**
  Lexed representable scientific-notation literals (`1e-1`) as exact `Decimal` (`crates/rizzdb-sql/src/lexer.rs`),
  preserved natural scale on bare `::numeric` via `PG_CAST_NUMERIC` + `Value::cast_unbounded_numeric`,
  enabled `serde_json` `arbitrary_precision` in `Cargo.toml` to keep exact integer/decimal JSON
  lexemes, allowed `'NaN'`/`'Infinity'`/`'-Infinity'` in SQL and `COPY` with IEEE-754 propagation,
  `NaN > finite` ordering in `cmp_i64_f64`, and `round_ties_even()` for `Float64`, widened
  overflowing SQL `SUM(Int64)` to exact `Decimal` via `Value::sum_accum` + `exec_agg_widening`
  fallback, wired `DataType::parse_assignment_value` for untyped string literals (`bytea`, `json`,
  `timestamp`, `float8`) in `INSERT`/`UPDATE`, and formatted `timestamp::text` with a space
  separator (`TimestampMicros::format_pg`).
- **Query & DML edge cases:** Rejected unprojected `ORDER BY` under `SELECT DISTINCT` with
  `SQLSTATE 42P10`, added `GROUP BY` output-alias resolution, added `SelectItem::QualifiedWildcard`
  (`t.*`), and padded omitted trailing columns with `DEFAULT`/`NULL` in short columnless `INSERT`.
- **Verification:** Added end-to-end tests in
  `crates/rizzdb-query/tests/fast/sql/expressions_cte.rs` (both `row` and `column` storage),
  `crates/rizzdb-server/tests/suite/pgwire_basic.rs`, and `tests/pg_regress/{select_distinct,float8}.sql`;
  `scripts/check-closeout.py --pre-push` (1,507/1,507), `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`,
  and `python3 -m unittest scripts/tests/verify_pg_compat_test.py` all passed.

