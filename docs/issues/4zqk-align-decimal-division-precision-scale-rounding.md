---
id: ISS-4zqk
title: "Align DECIMAL division precision, scale rounding, and AVG(numeric) return type with PostgreSQL"
status: planned
priority: P1
milestone: MS-0027
depends: []
created: 2026-12-12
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

## Tests

- Per-row (line-item, signed and absolute error = `0.00`) differential test reproducing Astra's
  `UPDATE sales SET total = (unit / 3) * 30000` across `row` and `column` tables against
  PostgreSQL 16.
- Scale-rounding tests for `INSERT`, `UPDATE`, `COPY`, `DEFAULT`, and `CAST(... AS NUMERIC(p, s))`
  covering positive and negative half-way ties (`1.005`, `-1.005`, `0.005`, overflow `22003`).
- `AVG(numeric)` precision tests above `2^53` (including `9007199254740993.01`, grouped `AVG`,
  empty/all-`NULL` `AVG`, and `pgwire` text + binary round-trip).
