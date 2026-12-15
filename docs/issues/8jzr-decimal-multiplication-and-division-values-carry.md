---
id: ISS-8jzr
title: "Decimal multiplication and division values carry the scale their static type declares"
status: in-progress
priority: P0
milestone: MS-0032
depends: []
created: 2026-12-15
adrs: [ADR-0026]
---

# ISS-8jzr — Decimal multiplication and division values carry the scale their static type declares

## Goal

Audit D1-F1/F2. `DataType::arith_result` declares `d * d` and `d / 3` at the common scale,
but the evaluator yields scale `s1 + s2` for `*` and PostgreSQL's division scale for `/`.
Consumers that trust the declared type (aggregate kernels, group keys, column vectors) read the
units at the wrong scale: `sum(price * qty)` returns 70970000 instead of 70.97, and
`max(round(d * d, 3))` panics in `kernels.rs`. When it closes, the static type of `*` and `/`
states the scale their values carry, every decimal pushed into a typed column has that column's
scale, and the audit's statements match PostgreSQL.
