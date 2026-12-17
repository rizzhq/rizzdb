---
id: MS-0041
title: "Memory manager, evictable metadata, out-of-row values, operator spill"
status: planned
created: 2026-12-15
---

# MS-0041 — Memory manager, evictable metadata, out-of-row values, operator spill

## Goal

Make the envelope's first line true ([target architecture](../target-architecture.md) sections 1 and 6): no architectural ceiling on
data relative to RAM, verified on data 10× the memory budget. Operator spill plugs in behind
the memory-reservation interface of ADR-0080.

- One memory manager with fixed shares (`ISS-gb38`); evictable run metadata (`ISS-eb22`).
- Out-of-row large values (`ISS-ysfa`).
- Spill in sort, aggregate, distinct and hash join (`ISS-49xd`).
- Consolidate primary keys onto ordered unique indexes (`ISS-mbzj`), then move the LSM authority out of `rizzdb-txn` with the reference store test-only (`ISS-bxvb`).
- Larger-than-memory nightly oracle (`ISS-25bb`).

## Exit criteria

1. All seven issues `done`.
2. The larger-than-memory oracle passes nightly: data at least 10× the memory budget, no crash,
   peak resident size within a fixed multiple of the budget.
3. A sort, an aggregate and a join whose state exceeds the query budget complete by spilling.
4. Zero functional and performance regressions on data that fits in memory.

## Protocol

Criterion 2 records data size, budget and peak resident size per run. Performance: the four benchmark suites of `MS-0032` (`oltp-embedded`, `fts-probe`, `eshop-analytics`, `rizzdb-sqlbench`), same host, builds alternated, median per benchmark, a regression is more than 10% slower.

## Scope

In: memory accounting across `rizzdb-lsm`, `rizzdb-txn`, `rizzdb-index` and the execution
crate; value storage; operator spill. Out: parallel execution (`MS-0010`; `ISS-0019`'s spill is
covered by `ISS-49xd`).
