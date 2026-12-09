---
id: ISS-0167
title: "Add SQL JSON path operators, typed JSON extractors, and CAST"
status: done
priority: P1
depends: []
created: 2026-12-07
closed: 2026-12-07
adrs: [ADR-0049]
---

# ISS-0167 — Add SQL JSON path operators, typed JSON extractors, and CAST

## Goal

RizzDB supports `DataType::Json` columns (`ADR-0010`), but SQL queries have no way to extract, cast, filter, group, sort, or aggregate values inside a `JSON` column. This issue delivers layer 1 of `ADR-0049`: SQL JSON path operators, typed JSON extractors, `CAST` / `::`, and expression `GROUP BY`.

## Behavior

1. **`rizzdb-core` JSON path helpers (`crates/rizzdb-core/src/json.rs`):**
   - Dot-separated path extraction (`"a.b.c"`, optional `"$."` prefix) over canonical `Json` values.
   - `json_extract_raw` (`Json` or `Null`), `json_extract_text` (`Text` or `Null`), `json_extract_i64` (`Int64` or `Null`), `json_extract_f64` (`Float64` or `Null`), `json_extract_bool` (`Bool` or `Null`), plus `json_flatten_scalars` for downstream subcolumn shredding and indexing.
2. **SQL Lexer & Parser (`crates/rizzdb-query/src/sql/`):**
   - Tokens `->` (`Arrow`), `->>` (`ArrowText`), `::` (`DoubleColon`).
   - Postfix operators `expr -> 'key'` (lowers to `JSON_EXTRACT`), `expr ->> 'key'` (lowers to `JSON_TEXT`), `expr::TYPE` and `CAST(expr AS TYPE)` (`SqlExpr::Cast`).
   - Scalar functions `JSON_EXTRACT`, `JSON_TEXT`, `JSON_INT`, `JSON_FLOAT`, `JSON_BOOL`.
   - Dot-path sugar `col.key` and `alias.col.key` when `col` is a live `DataType::Json` column in scope (and `col` is not a table/alias name), rewriting to `JSON_TEXT(col, 'key')`.
   - `GROUP BY` accepts arbitrary scalar expressions (`Vec<SqlExpr>`) in addition to plain columns.
3. **Evaluator, Binder & Describe:**
   - All JSON path expressions and `CAST` work in `SELECT`, `WHERE`, `GROUP BY`, `HAVING`, `ORDER BY`, `JOIN`, aggregates (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`), prepared queries (`$1`), and `PreparedSql::describe`.
   - Top-level `AND` conjuncts in `WHERE` split into pushable plain predicates (still using indexes) and post-filter computed predicates.
   - Strict `ADR-0010` typing: `NULL` propagates `NULL`; typed JSON accessors return `NULL` on missing key, JSON `null`, or incompatible JSON value kind; `CAST` errors on invalid parse.

## Tests

- Unit tests in `rizzdb-core` for nested paths, `$.` prefix, missing keys, explicit JSON `null`, type mismatches, floats/ints, booleans, arrays, and `json_flatten_scalars`.
- End-to-end SQL tests in `crates/rizzdb-query/tests/sql.rs` covering `->`, `->>`, chained `->`/`->>`, `col.key` / `alias.col.key`, `JSON_EXTRACT`/`JSON_TEXT`/`JSON_INT`/`JSON_FLOAT`/`JSON_BOOL`, `CAST` and `::`, `WHERE` pushdown + residual filter, `GROUP BY` on JSON expressions, `ORDER BY` on JSON expressions, aggregates over `JSON_INT`/`JSON_FLOAT`, prepared `$1` params, `PreparedSql::describe`, and `NULL`/missing/mismatch edge cases.

## Outcome

Implemented layer 1 of `ADR-0049`:
- Added `crates/rizzdb-core/src/json.rs` (`json_extract_path`, `json_extract_raw`, `json_extract_text`, `json_extract_i64`, `json_extract_f64`, `json_extract_bool`, `json_to_scalar`, `json_scalar_value`, `json_flatten_scalars`), `Json::from_value`, and `Value::format_text`.
- Added SQL lexer/parser support for `->`, `->>` (fusing chained steps), `::`, `CAST(expr AS TYPE)`, 2-part and 3+-part dot-path sugar (`col.key`, `col.a.b`, `alias.col.a.b`), typed JSON scalar functions (`JSON_EXTRACT`, `JSON_TEXT`, `JSON_INT`, `JSON_FLOAT`, `JSON_BOOL`), and arbitrary `GROUP BY` expressions (`Vec<SqlExpr>`).
- Updated `expr_eval.rs`, `binder.rs`, `describe.rs`, `subquery.rs`, and `sql/mod.rs` to split top-level pushable `WHERE` conjuncts from computed post-filters, resolve `GROUP BY` expressions and `SELECT` aliases, infer types and parameter types in `PreparedSql::describe`, and evaluate qualified/non-selected `ORDER BY` keys cleanly.
- Verified with `rizzdb-core` unit tests, `json_path_operators_typed_extractors_cast_and_expr_group_by` across both `row` and `column` storage, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, and `scripts/records.py check`.

