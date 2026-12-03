---
id: ISS-0036
title: "Projected ordered-index reads and storage range estimates in the cost model"
status: done
depends: [ISS-0032]
---

# ISS-0036 — Projected ordered-index reads and storage range estimates in the cost model

## Outcome

Ordered-index reads fetch only the needed columns (projected `multi_get`), and a range without
an `ORDER BY ... LIMIT` pushdown competes on cost with a storage estimate of its entries (run
block index): `COUNT(*)` over a range of 190k of 1M rows 3.6 s → 18 ms.

## Specs

Phases [61](../archive/phases/phase-61-projected-ordered-reads-and-range-costs.md)
