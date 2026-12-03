---
id: ISS-0032
title: "An unbounded ordered-index prefix competes on cost (bitmap / full scan)"
status: done
depends: [ISS-0001]
---

# ISS-0032 — An unbounded ordered-index prefix competes on cost (bitmap / full scan)

## Outcome

An ordered index whose equality prefix alone bounds no work no longer wins by rule: the cost
model compares it with the bitmap scan and the full scan when the bitmap can estimate its rows
(`COUNT(*)` over a 19 % category: 3.7 s → 5 ms on 1M products).

## Specs

Phases [59](../archive/phases/phase-59-unbounded-ordered-prefix-cost.md)
