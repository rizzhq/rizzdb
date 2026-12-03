---
id: ISS-0001
title: "Logical plan, rewrites & cost-based access paths"
status: done
depends: []
---

# ISS-0001 — Logical plan, rewrites & cost-based access paths

## Outcome

Typed `LogicalPlan` IR, 3VL optimizer, cost-based access-path selection (amending [ADR
0032](../adr/0032-filtered-facet-counts-and-bitmap-selection.md)), light-query PK fast path.

## Specs

Phases [31](../archive/phases/phase-31-logical-plan-and-cost-model.md)
