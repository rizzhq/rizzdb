---
id: ISS-4zqk
title: "Align DECIMAL division precision, scale rounding, and AVG(numeric) return type with PostgreSQL"
status: done
priority: P1
milestone: MS-0027
depends: []
created: 2026-12-12
adrs: [ADR-0026]
closed: 2026-12-12
---

# ISS-4zqk — Align DECIMAL division precision, scale rounding, and AVG(numeric) return type with PostgreSQL

## Goal

Astra's independent post-`MS-0026` assessment ([2026-12-12-astra.md](../reviews/2026-12-12-astra.md),
Section 2) identified three concrete `DECIMAL`/`NUMERIC` discrepancies against PostgreSQL 16 that
cause silent per-row monetary drift or unexpected rejections even when grand totals look right:

1. **Intermediate division precision:** loading 300 rows (`0.01` through `3.00` into `NUMERIC(18,2)`)
   and running `UPDATE sales SET total = (unit / 3) * 30000` produced 200 of 300 line items off by
   one cent (100 low, 100 high; `9,999.99` and `20,000.01` instead of `10,000.00` and `20,000.00`)
   because `Decimal` division in `crates/rizzdb-core/src/types.rs` keeps only 6 fractional digits
   for those operands instead of PostgreSQL's higher intermediate division scale.
2. **Target-column scale rounding on assignment:** inserting `1.005` into a `NUMERIC(18,2)` column
   succeeds with half-away-from-zero rounding (`1.01`) in PostgreSQL 16, whereas RizzDB rejects it
   with `SQLSTATE 22P02`.
3. **Lossy `AVG(numeric)` return type:** `AVG(numeric)` currently converts to `Float64`, turning
   `9007199254740993.01` into `9007199254740994.0` above `2^53`, whereas PostgreSQL returns an
   exact `NUMERIC`.

Align `DECIMAL`/`NUMERIC` division intermediate scale (using PostgreSQL-compatible high precision
within the 38-digit 128-bit representation), half-away-from-zero scale rounding on column
assignment / explicit `NUMERIC(p, s)` casts (while still rejecting integer-digit overflow with
`22003`), and exact `Decimal` return values for `AVG(numeric)` across `row` and `column` storage
and `pgwire`. Document the exact decimal arithmetic, rounding, and 38-digit limits with concrete
examples in `docs/postgresql-compatibility.md` (and amend `ADR-0026` in the same commit).

## Behavior

- **Intermediate `DECIMAL` division precision (`checked_div_mixed`):**
  - Selects the result scale using PostgreSQL 16's `select_div_scale` rule
    (`NUMERIC_MIN_SIG_DIGITS = 16`, base-10000 weight `qweight`,
    `rscale = max(16 - 4 * qweight, s1, s2, 0)`), clamped to `38 - int_digits` to fit RizzDB's
    38-digit 128-bit `Decimal`, with single-step half-away-from-zero rounding.
  - Preserves 20 fractional digits for `1.00 / 3` (`0.33333333333333333333`) and 16 fractional
    digits for `10.00 / 3` (`3.3333333333333333`), eliminating per-row cent drift on
    `UPDATE sales SET total = (unit / 3) * 30000`.
- **Target-column scale rounding on assignment and cast:**
  - SQL `INSERT`, `UPDATE`, `COPY FROM STDIN`, `DEFAULT`, and `CAST(... AS NUMERIC(p, s))`
    round excess fractional digits half-away-from-zero (`1.005` → `1.01`, `-1.005` → `-1.01`,
    `0.005` → `0.01`) via `Decimal::parse_rounded` / `Decimal::round_to_scale`.
  - Integer-digit overflow (including after rounding, e.g. `9.995` into `NUMERIC(3, 2)`) fails
    with `Error::NumericOverflow` (`SQLSTATE 22003`); malformed text fails with
    `Error::InvalidValue` (`SQLSTATE 22P02`).
  - Predicate comparisons (`try_coerce_cmp_literal`, `parse_pg_text_param`) remain strictly
    lossless and never round, so `WHERE amount = 1.005` does not match stored `1.01`.
- **Exact `AVG(numeric)` return type:**
  - `DataType::Decimal { .. }.avg_type()` returns `Some(DataType::Decimal { precision: 38, .. })`
    instead of `Float64` (`AVG(Int64)` and `AVG(Float64)` remain `Float64`).
  - Both the vectorized `Aggregator` (128-bit sparse and 192-bit general paths) and expression
    `AVG(expr)` compute exact `Decimal` quotients using 256-bit division and PostgreSQL's
    `select_div_scale` (e.g., `AVG(9007199254740993.01::NUMERIC(38,2))` → `9007199254740993.0100`),
    returning `NUMERICOID` (1700) in `Describe`, `RowDescription`, text, and binary `pgwire`.

## Tests

- Per-row (line-item, signed and absolute error = `0.00`) differential test reproducing Astra's
  `UPDATE sales SET total = (unit / 3) * 30000` across `row` and `column` tables against
  PostgreSQL 16.
- Scale-rounding tests for `INSERT`, `UPDATE`, `COPY`, `DEFAULT`, and `CAST(... AS NUMERIC(p, s))`
  covering positive and negative half-way ties (`1.005`, `-1.005`, `0.005`, overflow `22003`).
- `AVG(numeric)` precision tests above `2^53` (including `9007199254740993.01`, grouped `AVG`,
  empty/all-`NULL` `AVG`, and `pgwire` text + binary round-trip).

## Outcome

- Implemented PostgreSQL 16's `select_div_scale` rule (`NUMERIC_MIN_SIG_DIGITS = 16`, base-10000
  weight `qweight`, clamped to `38 - int_digits` with single-step half-away-from-zero rounding)
  in `crates/rizzdb-core/src/types.rs` (`Decimal::checked_div_mixed` and 192-bit `div_i192_by_u64`),
  eliminating per-row cent drift in `UPDATE sales SET total = (unit / 3) * 30000`.
- Added half-away-from-zero scale rounding on assignment, `COPY`, `DEFAULT`, and `CAST(... AS NUMERIC(p, s))`
  (`Decimal::parse_rounded`, `Decimal::round_to_scale`, `DataType::parse_assignment_value`) while
  rejecting integer-digit overflow with `Error::NumericOverflow` (`22003`) and keeping predicate
  coercions (`try_coerce_cmp_literal`, `parse_pg_text_param`) strictly lossless.
- Changed `AVG(numeric)` across `DataType::avg_type`, `describe.rs`, vectorized `aggregate.rs`
  (128-bit sparse and 192-bit general paths with per-column scale harmonization), and expression
  `AvgAcc` (`expr_eval.rs` / `fts_pushdown.rs`) to return exact `Decimal` (`NUMERICOID` 1700) in
  both text and binary `pgwire`.
- Amended `ADR-0026` (`2026-12-12, ISS-4zqk`) and documented concrete examples and the 38-digit
  bound in `docs/postgresql-compatibility.md`.
- Verified with `scripts/check-closeout.py --fast` (1460/1460 passed), `scripts/verify-pg-compat.py`
  against live PostgreSQL 16.16 (361/361 passed), and `docs/reviews/2026-12-12-astra/probe.py`
  (all `amounts` checks match PostgreSQL 16.16 on both `row` and `column` storage with 0/300 line
  items off by a cent).

