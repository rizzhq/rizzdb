---
id: ISS-yt0r
title: "Fix invalid regex truthiness and core PostgreSQL scalar operator gaps"
status: done
priority: P1
milestone: MS-0026
depends: []
created: 2026-12-11
closed: 2026-12-12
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

## Behavior

- **Invalid POSIX regex validation (`SQLSTATE 2201B`):**
  - Add `Error::InvalidRegularExpression { message: String }` to `crates/rizzdb-core/src/error.rs` and map it to `"2201B"` in `crates/rizzdb-server/src/wire.rs::sqlstate`.
  - Change `pg_regex_match` (`crates/rizzdb-query/src/sql/expr_eval.rs`) to return `Result<bool>` and validate syntax errors matching PostgreSQL 16: unbalanced `[` / `]` (honoring leading literal `]` in `[]...]` and `[^]...]`), invalid character ranges (`[z-a]`), unbalanced `(` / `)` (including stray top-level `)`), trailing `\` escape at end of pattern or character class, and invalid quantifier operands (`*`, `+`, `?` with no atom, chained like `a**`, or attached to `^`/`$` anchors).
- **`IS [NOT] DISTINCT FROM`:**
  - Parse `lhs IS [NOT] DISTINCT FROM rhs` in `crates/rizzdb-sql/src/parser.rs::parse_cmp_tail` into `SqlExpr::Func { name: "IS_DISTINCT_FROM" | "IS_NOT_DISTINCT_FROM", args: vec![lhs, rhs] }` so both operands evaluate once.
  - Evaluate in `expr_eval.rs` using `cmp_values_sql` (preserving strict type checks and numeric coercion, returning `Bool` and never `NULL`: `NULL IS NOT DISTINCT FROM NULL` is `TRUE`, `NULL IS DISTINCT FROM x` is `TRUE`).
  - Register `DataType::Bool` return type and cross-operand parameter type inference in `crates/rizzdb-sql/src/describe.rs` and `expr_eval.rs::infer_expr_type`.
- **JSON integer array indexing (`-> <int>` / `->> <int>`):**
  - Allow unary `-`/`+` before `parse_primary()` on the RHS of `->` and `->>` (`parse_json_key` in `parser.rs`) while preserving left-associative chaining (`j -> 'a' -> -1 ->> 'b'`).
  - Add `json_extract_index_{raw,text,i64,f64,bool}` in `crates/rizzdb-core/src/json.rs` supporting non-negative and negative indices (PostgreSQL counts negative indices from the end of the array; out-of-bounds or non-array documents return SQL `NULL`; `->` preserves JSON `null` as `Value::Json("null")` while `->>` returns SQL `NULL`).
  - Accept `Value::Int64` as the second argument of `JSON_EXTRACT` / `JSON_TEXT` / `JSON_INT` / `JSON_FLOAT` / `JSON_BOOL` in `expr_eval.rs`.
- **`LTRIM`, `RTRIM`, `BTRIM`, and `POSITION(sub IN str)`:**
  - Parse `POSITION(sub IN str)` in `parser.rs` (parsing `sub` with `parse_concat()` so `IN` is not consumed as an `IN`-list predicate) into `SqlExpr::Func { name: "POSITION", args: vec![sub, str] }`.
  - Implement `LTRIM(s [, chars])`, `RTRIM(s [, chars])`, `BTRIM(s [, chars])` (defaulting to ASCII space `' '` matching PostgreSQL 16; `NULL` propagates) and `POSITION(sub IN str)` (1-based Unicode character index, `1` for empty needle, `0` if not found, `NULL` propagates) in `expr_eval.rs`, plus `describe.rs` return/param type inference.

## Tests

- Unit tests in `crates/rizzdb-core/src/json.rs` for positive, negative, out-of-bounds, JSON `null`, and non-array integer indexing.
- Fast SQL tests in `crates/rizzdb-query/tests/fast/sql/expressions_cte.rs` across `row` and `column` storage covering:
  - Malformed regex patterns returning `Error::InvalidRegularExpression` (and valid `[]a]`, `[^]a]`, `a|` succeeding), plus `WHERE` predicate error propagation.
  - `IS DISTINCT FROM` and `IS NOT DISTINCT FROM` across `NULL`, equal/unequal scalars, numeric coercion (`1` vs `1.0`), type mismatch errors, and `WHERE` filtering.
  - JSON `->` / `->>` integer array indexing (positive, negative, chained `-> 'a' -> -1 ->> 'k'`, out-of-bounds, non-array, JSON `null` element).
  - `LTRIM`, `RTRIM`, `BTRIM` (1-arg space-only vs 2-arg custom chars, `NULL` propagation) and `POSITION(sub IN str)` (ASCII, multi-byte UTF-8, empty needle, missing, `NULL`).
- Server `pgwire` `sqlstate()` unit test verifying `Error::InvalidRegularExpression` maps to `2201B`.

## Outcome

- Added [`Error::InvalidRegularExpression`](crates/rizzdb-core/src/error.rs) (mapped to PostgreSQL `SQLSTATE 2201B` in [`sqlstate`](crates/rizzdb-server/src/wire.rs)) and updated [`pg_regex_match`](crates/rizzdb-query/src/sql/expr_eval.rs) to return `Result<bool>` and reject malformed POSIX regex syntax (unbalanced `[]`/`()`, invalid ranges, trailing `\`, invalid/bare/anchor quantifiers) while preserving valid POSIX cases (`[]a]`, `[^]a]`, `a|`).
- Added `IS [NOT] DISTINCT FROM`, signed JSON array integer indexing (`->` / `->>` with `Int64`, including negative indexing and chaining), `LTRIM` / `RTRIM` / `BTRIM` (defaulting to ASCII space `' '` matching PostgreSQL 16), and `POSITION(sub IN str)` (UTF-8 character index) across `rizzdb-core`, `rizzdb-sql` (`parser.rs`, `describe.rs`), and `rizzdb-query` (`expr_eval.rs`), outlining `parse_position` and `parse_json_key` with `#[inline(never)]` to preserve debug-build recursion stack headroom.
- Added unit and fast SQL tests in `crates/rizzdb-core/src/json.rs`, `crates/rizzdb-query/tests/fast/sql/expressions_cte.rs`, and `crates/rizzdb-server/src/wire.rs`.
- Verified with `scripts/check-closeout.py --fast` (1,449 / 1,449 CI nextest tests, clippy, rustdoc, doctests, `xtask`, `--no-default-features`).


