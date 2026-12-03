---
id: ISS-0034
title: "Streamed join probe side under an aggregate"
status: done
depends: [ISS-0033]
---

# ISS-0034 — Streamed join probe side under an aggregate

## Outcome

An aggregate over a join streams its probe side (a table scan) batch by batch into the aggregate
instead of materializing the join: "Category Price Stats" over 1M products +61 → +0 MiB, four at
once +109 → +1 MiB.

## Specs

Phases [62](../archive/phases/phase-62-streamed-join-probe-side.md)
