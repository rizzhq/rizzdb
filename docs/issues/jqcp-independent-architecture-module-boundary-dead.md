---
id: ISS-jqcp
title: "Independent architecture, module-boundary, dead-code, and ADR/README gap review"
status: planned
priority: P1
milestone: MS-0018
depends: []
created: 2026-12-08
---

# ISS-jqcp — Independent architecture, module-boundary, dead-code, and ADR/README gap review

## Goal

Over ~40 issues landed in a few days across `MS-0014`, `MS-0017`, and follow-up demo/engine tuning
(storage compression, dynamic JSON subcolumns & bitmaps, vectorized expression projection, 1-key
hash aggregation, gap coalescing, parallel bulk load/index builds, striped `EventStore` locks, and
the shared Preact UI). The workspace now stands at ~276k LOC (`rizzdb-txn` 82k, `rizzdb-query` 51k,
`rizzdb-lsm` 38k, `rizzdb-log` 29k, `rizzdb-bench` 21k, `rizzdb-index` 15k, `rizzdb-demo-shop` 15k)
and `docs/reviews/` has no current review.

Before starting the next feature milestone, conduct a fresh, independent architecture and code-health
review (without reading archived reviews in `docs/archive/reviews/`):

1. **Crate & module boundaries:** Evaluate cohesion and coupling across `rizzdb-txn`, `rizzdb-lsm`,
   `rizzdb-query`, `rizzdb-index`, `rizzdb-log`, `rizzdb-otel`, and `rizzdb-demo-shop`, identifying
   oversized files, leaky abstractions, and misplaced responsibilities (feeding `ISS-92d3`).
2. **Dead code & duplicated fast paths:** Identify unreachable/obsolete code paths, duplicate logic
   between row/column/JSON/index paths, and unnecessary test seams or config knobs left over from
   iterative tuning.
3. **Invariants & safety check:** Spot-check memory-budget enforcement (`QueryMemoryPool`), lock
   ordering / concurrency invariants, crash-recovery boundaries for new formats (FSST/RLE/LZ4/Zstd,
   `JsonShredded`, `bulk_load`), and `unsafe` hygiene.
4. **ADR & `README.md` sync:** Check every significant architectural/format/contract decision made
   since `ADR-0046` (storage compression codecs, per-column `DESC` indexes, `bulk_load` & `Executor`
   parallelism, disk-served Preact assets, etc.) and backfill concise ADRs or dated amendments where
   missing; update `README.md` so crates, architecture, and capabilities match the built engine.

When this issue closes:
- An independent review report is committed under `docs/reviews/` with prioritized, concrete
  findings (distinguishing real tech debt from acceptable complexity).
- Missing ADRs / amendments are written and `README.md` is updated to match current reality.
- Any real defect found is filed as an issue (`P0` if safety/liveness/resource-bound); structural
  refactor items are fed into `ISS-92d3`.

