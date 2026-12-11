---
id: ISS-6y3w
title: "Keep decimal predicates exact when selecting and mutating rows"
status: done
priority: P0
milestone: MS-0026
depends: []
split-from: ISS-z1w5
created: 2026-12-11
closed: 2026-12-11
---

# ISS-6y3w — Keep decimal predicates exact when selecting and mutating rows

## Goal

Prevent DECIMAL comparisons against fixed-point SQL literals from modifying unrelated rows.
[Astra's review](../reviews/2026-12-11-astra.md#decimal-row-selection) shows that equality
to 90071992547409.92 also selects, updates and deletes the adjacent .93 value in DECIMAL(18,2).
The original INSERT preserves both values. At ordinary prices, n + 0.20 = 0.30 misses a
DECIMAL(12,2) value of 0.10.

Preserve exact fixed-point values through expression parsing, type resolution, predicate
pushdown and execution. Compare SELECT, UPDATE and DELETE with PostgreSQL across literal,
explicit decimal cast and numeric parameter forms, positive and negative boundaries, indexed
and scan paths, and both layouts. Verify affected IDs, RETURNING, and surviving rows after
reopen. Check arithmetic result values and wire types as well.

## Behavior

- **Exact fixed-point SQL literals (`Decimal::parse_untyped` in `rizzdb-core`, `parse_literal` /
  `parse_postfix` / `CAST` in `rizzdb-sql`):**
  - Fixed-point decimal tokens (`Token::Decimal(text)`, both positive and negated via unary `-`)
    are parsed directly into exact `Value::Decimal` at their natural scale (trimming leading
    integer zeros, and trimming excess trailing fractional zeros only when required to fit the
    current 18-digit `Decimal` bound without losing any non-zero digits). Fixed-point literals
    that still exceed 18 significant digits return an `InvalidValue` error instead of silently
    degrading to IEEE-754 `Float64`. Scientific-notation literals (`Token::Float`) remain
    `Value::Float64`.
  - Consequently, `SELECT 0.1 + 0.2 = 0.3` returns `true`, `n + 0.20 = 0.30` matches `0.10`,
    and `WHERE n = 90071992547409.92` on `DECIMAL(18, 2)` compares exact scaled units (matching
    only `.92`, never `.93`) across `SELECT`, `UPDATE`, and `DELETE`, on both `row` and `column`
    tables, indexed and unindexed.
- **Comparison pushdown & mixed-numeric routing (`try_coerce_cmp_literal`, `expr_has_non_coercible_mixed_cmp`):**
  - `Value::try_coerce_cmp_literal` losslessly coerces `Value::Decimal` against `DataType::Decimal`
    (when rescaling does not lose digits or overflow) and `DataType::Int64` (exact integers), and
    promotes `Value::Decimal` to `DataType::Float64` when comparing against a `Float64` column
    (matching PostgreSQL's `numeric -> float8` promotion and `sql_cmp_mixed`).
  - When a `Decimal` literal cannot be rescaled losslessly to a narrower `Decimal` column (e.g.
    `DECIMAL(18, 2)` compared to `90071992547409.925`), `try_coerce_cmp_literal` returns `None` and
    `expr_has_non_coercible_mixed_cmp` (now recursing into `IsNull`, `Neg`, and `InSet` as well as
    `And`/`Or`/`Not`/`Cmp`) routes evaluation through `expr_eval`'s exact `i128` `cmp_mixed`.
- **PostgreSQL wire parameters (`decode_text_param` / `decode_pg_text_oid`):**
  - Text parameters bound against an inferred `Decimal` column that have finer scale than the
    column (e.g. `WHERE n = $1` with `Decimal("90071992547409.925")`) fall back to
    `Decimal::parse_untyped` so predicates compare accurately while `INSERT`/`UPDATE` still enforce
    column precision and scale.

## Tests

- `crates/rizzdb-core/src/types.rs` unit tests: `Decimal::parse_untyped` (positive/negative,
  boundaries `±9999999999999999.99`, `±90071992547409.92`/`.93`, leading zeros, trailing zeros,
  >18-digit rejection) and `try_coerce_cmp_literal` for `Decimal` vs `Decimal`/`Int64`/`Float64`.
- `crates/rizzdb-query/tests/fast/sql/expressions_cte.rs`:
  - `decimal_predicates_stay_exact_across_select_update_delete_and_reopen`: tests both `row` and
    `column` storage, with and without `ORDERED` index, across bare literals, explicit casts,
    positional `$1` parameters, positive & negative boundaries (`±90071992547409.91/.92/.93`),
    `n + 0.20 = 0.30`, finer-scale literals (`90071992547409.925`, `(c >= 1.50) IS NULL`),
    `RETURNING`, affected counts, arithmetic result values/types (`0.1 + 0.2 = 0.3`, `1.25 * 2.40`),
    and surviving rows after `Engine` reopen.
- `crates/rizzdb-server/tests/suite/pgwire_extended.rs`:
  - Verify wire type OID (`1700` `NUMERIC`) for decimal literal arithmetic (`SELECT 0.1 + 0.2`) and
    exact `SELECT`/`UPDATE`/`DELETE` with literal and `NUMERIC` parameter forms over `pgwire`.

## Outcome

Delivered as specified:

- Added `Decimal::parse_untyped` / `Decimal::parse_untyped_signed`, `Value::parse_decimal_untyped`
  / `Value::parse_decimal_untyped_signed`, `DataType::parse_pg_text_param`, and
  `Decimal -> Float64` comparison literal promotion in `crates/rizzdb-core/src/types.rs`
  (`ADR-0026`).
- Updated `crates/rizzdb-sql/src/parser.rs` (`parse_literal`, `try_parse_decimal_postfix_cast`,
  and `CAST`) so fixed-point SQL literals (`Token::Decimal`) parse directly into exact
  `Value::Decimal` instead of degrading to `f64`, while scientific-notation literals (`Token::Float`)
  remain `Value::Float64`; extracted `try_parse_decimal_postfix_cast` as `#[inline(never)]` to keep
  recursive debug-mode stack frames bounded under `MAX_EXPR_DEPTH`.
- Extended `crates/rizzdb-sql/src/binder.rs` (`try_cast_special` for literal `CAST`),
  `crates/rizzdb-query/src/sql/expr_eval.rs` (`expr_has_non_coercible_mixed_cmp` recursing into
  `IsNull`, `Neg`, and `InSet`), and `crates/rizzdb-server/src/wire.rs` (`parse_pg_text_param`
  allowing finer-scale `NUMERIC` parameters in `WHERE` comparisons while preserving column
  validation on writes).
- Added unit tests in `crates/rizzdb-core/src/types.rs`, end-to-end `row`/`column` + indexed/scan +
  reopen tests in `crates/rizzdb-query/tests/fast/sql/expressions_cte.rs`, and `pgwire` OID/param
  tests in `crates/rizzdb-server/tests/suite/pgwire_extended.rs`.
- Verification gate: `scripts/check-closeout.py --fast` passed locally (`fmt`, `records check`,
  uncached `xtask check-disallowed`, `clippy --all-targets`, `clippy --lib --bins`, `rustdoc`,
  `--no-default-features`, doctests, and `1,427/1,427` `nextest --profile ci` tests). Hosted CI
  monitored via `scripts/watch-ci.py` on push.
