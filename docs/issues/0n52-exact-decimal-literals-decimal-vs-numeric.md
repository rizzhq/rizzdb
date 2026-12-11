---
id: ISS-0n52
title: "Support full 128-bit DECIMAL(p, s) precision up to 38 digits"
status: planned
priority: P1
milestone: MS-0026
depends: [ISS-6y3w]
created: 2026-12-11
---

# ISS-0n52 — Support full 128-bit DECIMAL(p, s) precision up to 38 digits

## Goal

Live PostgreSQL 16 differential testing showed that `DECIMAL(p, s)` / `NUMERIC(p, s)` rejects
precisions above 18 even though `README.md` and `docs/postgresql-compatibility.md` advertise
exact 128-bit `DECIMAL`/`NUMERIC` arithmetic:

- `SELECT 12345678901234567890.12345::numeric(25,5) + 0.87655::numeric(25,5)` fails with:
  `XX000: invalid schema: Decimal(25, 5): needs 1 ≤ p ≤ 18 and s ≤ p` (PostgreSQL 16 returns
  `12345678901234567891.00000`).

*(Note: exact fixed-point parsing and comparison of untyped decimal literals such as
`SELECT 0.1 + 0.2 = 0.3` and `WHERE c >= 1.50` is tracked separately as P0 in `ISS-6y3w`.)*

When this issue closes:

- `DECIMAL(p, s)` / `NUMERIC(p, s)` supports full 128-bit decimal precision (`1 <= p <= 38`,
  `0 <= s <= p`) across schema validation, row and column storage codecs, WAL/catalog encoding,
  ordered/bitmap index keys, expressions, aggregates, and `pgwire` text/binary formatting.
- Out-of-range `(p, s)` specifications return `SQLSTATE 22023` (`invalid_parameter_value`) rather
  than `XX000`, and arithmetic overflow beyond 128-bit bounds returns `SQLSTATE 22003`
  (`numeric_value_out_of_range`).
- Unit, storage round-trip (`row` and `column`), and PostgreSQL 16 differential tests cover
  high-precision (`p > 18` up to `38`) literals, casts, arithmetic, aggregates, and index scans.
