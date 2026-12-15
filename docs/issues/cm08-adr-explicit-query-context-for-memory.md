---
id: ISS-cm08
title: "ADR: explicit query context for memory, cancellation and limits"
status: done
priority: P1
milestone: MS-0036
depends: []
created: 2026-12-15
adrs: [ADR-0080]
closed: 2026-12-15
---

# ISS-cm08 — ADR: explicit query context for memory, cancellation and limits

## Goal

Budget and cancellation live in thread-locals and are charged at about 150 call sites each, often after the memory is already held. Write the ADR for the query context passed to operators, the single memory-reservation interface of blocking operators (with spill as a later implementation of it), byte-capped batches and the depth-checked tree visitor ([target architecture](../target-architecture.md) section 3).

## Outcome

ADR-0080 fixes the resource model MS-0038 and MS-0041 build on:

- **`QueryCtx`:** one `Sync` value per statement execution (memory account, cancel state with a
  `Clock` deadline, limits, statement time, catalog snapshot), passed explicitly; lower crates see
  a small trait in `rizzdb-core`. No thread-local or global carries per-statement state.
- **Memory:** one `reserve` / `try_grow` interface called before allocation; a refused `try_grow`
  is where spill plugs in later.
- **Batches:** created only through the context, capped at 8192 rows and 256 KiB, each carrying
  its reservation.
- **Cancellation:** checked by the pipeline driver at every batch handover.
- **Depth:** one visitor over trees with private children, counting against `Limit::TreeDepth`.

The inventory counted about 143 `check_cancel`, 56 `charge_checked`, 60 `BudgetGuard::new` and 98
`reserve` call sites that this replaces.
