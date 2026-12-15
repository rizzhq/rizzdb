---
id: ISS-8jzr
title: "Decimal multiplication and division values carry the scale their static type declares"
status: done
priority: P0
milestone: MS-0032
depends: []
created: 2026-12-15
adrs: [ADR-0026]
closed: 2026-12-15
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

## Outcome

`DataType::arith_result` now states the scale the values carry: `*` gives scale `s1 + s2`
(precision widened, capped at 38), and `/` gives precision 38 and scale `max(s1, s2, 16)`
within the integer digits the operands need; the evaluator divides to exactly that scale
(`Decimal::checked_div_fixed`). Every quotient has one scale on every path (SELECT,
aggregates, group keys, materialized CTEs), as the user chose (16 places, not PostgreSQL's
per-value scale); `1.00/3` is `0.3333333333333333`. `sum(price * qty)` returns `70.97`, and
`max(round(d * d, 3))` no longer panics. The difference from PostgreSQL's division scale is
for MS-0034's compatibility record. ADR-0026 amended; regression test
`decimal_products_and_quotients_aggregate_at_their_stated_scale`.
