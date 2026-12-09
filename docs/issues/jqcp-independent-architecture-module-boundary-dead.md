---
id: ISS-jqcp
title: "Independent architecture, module-boundary, dead-code, and ADR/README gap review"
status: done
priority: P1
milestone: MS-0018
depends: []
created: 2026-12-08
adrs: [ADR-0051, ADR-0002, ADR-0040]
closed: 2026-12-09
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
2. **Subtraction, dead code & misaligned features/approaches:** Explicitly hunt for features,
   abstractions, storage/query paths, flags, or historical approaches that were introduced for an
   earlier phase or workaround and no longer fit the overall architecture — recommend concrete
   candidates for **deletion/pruning**, alongside dead code, duplicate fast paths, and leftover
   test seams or config knobs.
3. **Invariants & safety check:** Spot-check memory-budget enforcement (`QueryMemoryPool`), lock
   ordering / concurrency invariants, crash-recovery boundaries for new formats (FSST/RLE/LZ4/Zstd,
   `JsonShredded`, `bulk_load`), and `unsafe` hygiene.
4. **ADR & `README.md` sync:** Check every significant architectural/format/contract decision made
   since `ADR-0046` (storage compression codecs, per-column `DESC` indexes, `bulk_load` & `Executor`
   parallelism, disk-served Preact assets, etc.) and backfill concise ADRs or dated amendments where
   missing; update `README.md` so crates, architecture, and capabilities match the built engine.

When this issue closes:
- An independent review report is committed under `docs/reviews/` with prioritized, concrete
  findings — including an explicit **"Delete / Prune" candidate list** (misaligned features,
  obsolete approaches, dead code) for user decision, distinguishing real tech debt from acceptable
  complexity.
- Missing ADRs / amendments are written and `README.md` is updated to match current reality.
- Any real defect found is filed as an issue (`P0` if safety/liveness/resource-bound); approved
  removals and structural refactor items are fed into `ISS-92d3` (or dedicated removal issues).

## Outcome

Completed the fresh, independent architecture and code-health review (without reading any existing
reviews in `docs/reviews/` or `docs/archive/reviews/`):

1. **Review report:** Committed [docs/reviews/architecture-review-2026-12.md](../reviews/architecture-review-2026-12.md)
   covering crate/module boundaries, invariants & safety spot-checks, an explicit **6-item
   "Delete / Prune" candidate list (`PRUNE-1`–`PRUNE-6`)** for user decision, and a prioritized
   Tier-1/Tier-2 production split plan fed into `ISS-92d3`.
2. **Two P0 defects discovered and filed immediately:**
   - **`ISS-q8k5` (P0, Data Safety):** Concurrent `Engine::backup` (`ADR-0040`) and direct-run
     `Engine::bulk_load` (`ADR-0051`) race between `BackupPoint::Held` and `BackupPoint::Sealed`,
     allowing a WAL-less checkpoint at `t0 + 1` to break recovery from the held manifest + WAL.
   - **`ISS-5j6j` (P0, Resource Bound):** `SparseGroups::fold` in `crates/rizzdb-query/src/aggregate.rs`
     grows wide-span `Int64` group tables across the entire scan without calling `crate::budget::charge`,
     bypassing `QueryMemoryPool` until `finish_sparse_columns()` (and `Aggregator::new_group` does not
     charge `Text` key payload bytes).
3. **ADR & `README.md` sync:**
   - Added **`ADR-0051`** (*Direct-run bulk load and Executor-based parallel encoding and index
     builds*, linked to `ISS-tnbh`, `ISS-tcj1`, `ISS-jqcp`), amended **`ADR-0002`** and
     **`ADR-0040`** (`amended-by: [ADR-0051]`), and amended **`ADR-0034`** for Analyze-then-Encode
     (`ISS-tcj1`) and low-cardinality FSST skip (`ISS-4paf`).
   - Updated `README.md` with dynamic JSON subcolumns & path indexes (`ADR-0049`), typed column
     compression codecs (`ADR-0034`), per-column `DESC` ordered indexes (`ADR-0029`), direct-run
     `bulk_load` & parallel encoding (`ADR-0051`), optional `tls` (`ADR-0050`), disk-served Preact
     UI assets (`ADR-0048`), and `rizzdb-sqlbench`.

### Verification gate

Docs/records-only change: `scripts/records.py check` and `cargo xtask check-disallowed` (validating
all 670+ files, ADR cross-references, `amended-by` links, and placeholders) passed locally; hosted
`Records` workflow verified on push.


