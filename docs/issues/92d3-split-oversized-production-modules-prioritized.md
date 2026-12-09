---
id: ISS-92d3
title: "Split oversized production modules prioritized by the architecture review"
status: in-progress
priority: P2
milestone: MS-0018
depends: [ISS-jqcp]
created: 2026-12-08
adrs: [ADR-0050]
---

# ISS-92d3 — Split oversized production modules prioritized by the architecture review

## Goal

Several production source files grew into multi-thousand-line monoliths during the demo and
performance sprint, hurting navigation, reviewability, and incremental clarity:
- `crates/rizzdb-lsm/src/encoding.rs` (5,391 LOC)
- `crates/rizzdb-demo-shop/src/admin.rs` (4,435 LOC)
- `crates/rizzdb-bench/src/experiments.rs` (3,886 LOC)
- `crates/rizzdb-log/src/wal.rs` (3,449 LOC)
- `crates/rizzdb-index/src/fts.rs` (3,144 LOC)
- `crates/rizzdb-query/src/plan.rs` (3,067 LOC), `facets.rs` (2,784 LOC), `sql/expr_eval.rs`
  (2,531 LOC), `kernels.rs` (2,501 LOC), `aggregate.rs` (2,168 LOC)
- `crates/rizzdb-lsm/src/run/fetch.rs` (2,280 LOC)

Using the prioritized list from the independent architecture review (`ISS-jqcp`,
`docs/reviews/architecture-review-2026-12.md`), execute both:
1. **Pruning & simplification:** Delete user-approved items from `PRUNE-1`–`PRUNE-6`
   (`AppendOnlyColumnar`, production `encoding::candidates`, dead code, misplaced `bulk_load`,
   obsolete bench experiments, optional `events` feature), amending/superseding ADRs where
   contracts change.
2. **Tier-1 module splits:** Split the highest-ROI monolithic production files into cohesive
   submodules without changing runtime behavior:
   - `crates/rizzdb-lsm/src/encoding.rs` (5,391 LOC) → `encoding/{mod,for_pack,decode,fused,json_shred,analyze}.rs`
   - `crates/rizzdb-demo-shop/src/admin.rs` (4,435 LOC) → `admin/{mod,storefront,users,orders,inventory,products,dashboard}.rs`
   - `crates/rizzdb-index/src/fts.rs` (3,144 LOC) → `fts/{mod,tokenize,disk,bulk,search}.rs`
   - `crates/rizzdb-query/src/plan.rs` (3,067 LOC) & `facets.rs` (2,784 LOC)
   - `crates/rizzdb-txn/src/checkpoint_capture.rs` (extract `bulk_load.rs`)

When this issue closes:
- Approved obsolete features, misaligned approaches, and dead code from `ISS-jqcp` are cleanly
  removed (net LOC reduction recorded in `## Outcome`).
- The production modules selected in `ISS-jqcp` are split into clean, cohesive submodules (pure move
  commits kept separate from logic edits or removals).
- Remaining public APIs, on-disk/wire formats, and performance characteristics are intact, and the
  full closeout verification matrix passes.

