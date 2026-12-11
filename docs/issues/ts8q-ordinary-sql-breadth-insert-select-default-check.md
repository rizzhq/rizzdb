---
id: ISS-ts8q
title: "Expressions and types: DECIMAL arithmetic, numeric coercion, operators, and core scalar/date functions"
status: done
priority: P1
milestone: MS-0020
depends: []
created: 2026-12-11
adrs: [ADR-0010, ADR-0026]
closed: 2026-12-11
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

## Behavior

- **Exact `DECIMAL` arithmetic (`rizzdb-core`, `rizzdb-query`):**
  - Support `+`, `-`, `*`, `/`, and `%` on `Decimal` operands using 128-bit intermediate math (`ADR-0026`):
    - `+`, `-`, `%`: align to `s = max(s1, s2)` in `i128`; checked range `|units| < 10^18`; `%` rejects zero divisor.
    - `*`: exact `i128` product at `s1 + s2`, rounding half-away-from-zero to fit `<= 18` digits if `s1 + s2 > 18` or `|prod| >= 10^18`.
    - `/`: rejects zero divisor; computes quotient at `target_scale = max(s1, s2, 6)` clamped to `18 - int_digits` with half-away-from-zero rounding (overflow error if `int_digits > 18`).
- **Implicit numeric coercion (`Int64` ↔ `Float64` / `Decimal`, `Decimal` ↔ `Float64`):**
  - Numeric promotion lattice: `Int64 + Decimal -> Decimal`, `Int64 + Float64 -> Float64`, `Decimal + Float64 -> Float64`, `Decimal(p1, s1) + Decimal(p2, s2) -> Decimal(18, max(s1, s2))`.
  - Updated `DataType::common_type`, `Value::coerce_to_type`, `Value::coerce_numeric_literal` (including `Int64 -> Float64` on `INSERT`/`UPDATE`), `Value::sql_cmp_mixed` (exact `i64` vs `f64` and `i128` `i64` vs `Decimal` comparisons), `Value::sum_accum`, `eval_arith`, `UPDATE` arithmetic expressions, and `binder.rs` (pushdown-preserving literal coercion for `float_col > 0`, `dec_col > 10`, plus `expr_eval` fallback for non-coercible mixed comparisons such as `int_col > 1.5` or `int_col = float_col`).
- **Operators `||` and `%`:**
  - Lexer/parser support for `%` (`SqlArithOp::Mod`, multiplicative precedence; checked `i64::MIN % -1 == 0`, divide-by-zero error) and `||` (string concatenation below additive / above comparison precedence, `NULL`-propagating, converting non-null scalar operands to text when concatenated with `Text`), plus `CONCAT(...)` (PostgreSQL `NULL`-skipping text concatenation) and `MOD(a, b)`.
- **Core math & date/time functions:**
  - `ROUND(x)` and `ROUND(x, digits)` (half-away-from-zero on `Int64`, `Float64`, and `Decimal`, supporting negative `digits`), plus `FLOOR(x)` and `CEIL(x)`/`CEILING(x)`.
  - `CURRENT_TIMESTAMP` (bare keyword or `CURRENT_TIMESTAMP()`), `NOW()`, and `CURRENT_DATE` (bare keyword) returning UTC `Timestamp` / `Date` (evaluated consistently per statement).
  - `DATE_TRUNC(field, source)` supporting `microsecond(s)`, `millisecond(s)`, `second(s)`, `minute(s)`, `hour(s)`, `day(s)`, `week(s)` (ISO Monday), `month(s)`, `quarter(s)`, `year(s)`, `decade`, `century`, `millennium` on `Timestamp` and `Date` (returning `Timestamp`).
  - `EXTRACT(field FROM source)` and `DATE_PART(field, source)` supporting `YEAR`, `QUARTER`, `MONTH`, `WEEK` (ISO), `DAY`, `DOY`, `DOW` (0=Sun..6=Sat), `ISODOW` (1=Mon..7=Sun), `HOUR`, `MINUTE`, `SECOND`, `MILLISECONDS`, `MICROSECONDS`, and `EPOCH` (returning `Float64`).
  - Typed SQL date/timestamp literals `DATE 'YYYY-MM-DD'` and `TIMESTAMP 'YYYY-MM-DD[T| ]HH:MM:SS[.ffffff][Z|+00[:00]]'` (updating `TimestampMicros::parse` to also accept space separator and UTC `Z`/`+00:00` suffix).

## Tests

- Unit tests in `crates/rizzdb-core` for `Decimal` arithmetic (`+`, `-`, `*`, `/`, `%`, rounding, overflow, div-by-zero), `sql_cmp_mixed` (exact `i64` vs `f64` near `2^53` and `i64` vs `Decimal`), `common_type`, `coerce_to_type`, and `TimestampMicros::parse` space/`Z` forms.
- SQL integration tests in `crates/rizzdb-query/tests/fast/sql/expressions_cte.rs` covering `DECIMAL` arithmetic, `float_col > 0`, `int_col > 1.5`, `dec_col = 10`, `int_col + float_col`, `dec_col * int_col`, `CASE`/`COALESCE` mixed numeric types, `INSERT`/`UPDATE` `Int64 -> Float64`, `||`, `CONCAT`, `%`, `MOD`, `ROUND`, `FLOOR`, `CEIL`, `CURRENT_TIMESTAMP`, `NOW()`, `CURRENT_DATE`, `DATE_TRUNC`, `EXTRACT`, `DATE_PART`, and `DATE`/`TIMESTAMP` literals.
- Differential checks against SQLite/exact expectations for numeric coercion, `%`, `||`, and `ROUND` in `crates/rizzdb-query/tests/fast/sql/expressions_cte.rs` and `crates/rizzdb-query/tests/fast/sqllogictest.rs`.

## Outcome

- Added checked 128-bit `Decimal` arithmetic (`+`, `-`, `*`, `/`, `%`, division scale `max(s1, s2, 6)` clamped to `18 - int_digits` with half-away-from-zero rounding), `ROUND`/`FLOOR`/`CEIL`, mixed numeric comparison (`sql_cmp_mixed`: exact `i64` vs `f64`, 128-bit `i64` vs `Decimal`, `Decimal` vs `Float64`), numeric promotion lattice (`Int64 -> Decimal -> Float64`) across `common_type`, `coerce_to_type`, `coerce_numeric_literal`, `sum_accum`, `eval_numeric_arith`, and `try_cast_special`, plus `TimestampMicros::parse` space/`Z`/`+00:00` support and `DATE_TRUNC` / `EXTRACT` / `DATE_PART` in `crates/rizzdb-core/src/types.rs` (preserving the single `ADR-0026` type-dispatch point).
- Extended `crates/rizzdb-sql` (`lexer.rs`, `parser.rs`, `binder.rs`, `describe.rs`) with `%` (`SqlArithOp::Mod`), `||` (`CONCAT_OP` below additive / above comparison), `EXTRACT(field FROM expr)`, bare `CURRENT_TIMESTAMP` / `CURRENT_DATE`, lossless pushdown-preserving numeric literal coercion in `binder.rs` (`float_col > 0`, `dec_col = 20`, `int_col = 1.0`), and full type inference in `describe.rs`.
- Extended `crates/rizzdb-query/src/sql/` (`expr_eval.rs`, `vec_expr.rs`, `mod.rs`) with `CONCAT_OP`, `CONCAT`, `MOD`, `ROUND`, `FLOOR`, `CEIL`/`CEILING`, statement-consistent `CURRENT_TIMESTAMP`/`NOW()`/`CURRENT_DATE`, `DATE_TRUNC`, `EXTRACT`/`DATE_PART`, `UPDATE` arithmetic delegation to `eval_arith`, and schema-aware row-eval routing for non-coercible mixed-numeric comparisons (`int_col > 1.5`, `int_col > float_col`).
- Amended `ADR-0010` and `ADR-0026`.
- Verified with `scripts/check-closeout.py --fast` (1,398/1,398 nextest `ci` tests passed, including new unit tests in `crates/rizzdb-core`, SQL integration tests in `crates/rizzdb-query/tests/fast/sql/expressions_cte.rs`, and SQLite 3 differential queries in `crates/rizzdb-query/tests/fast/sqllogictest.rs`).

