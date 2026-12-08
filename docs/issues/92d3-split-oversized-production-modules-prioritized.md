---
id: ISS-92d3
title: "Split oversized production modules prioritized by the architecture review"
status: planned
priority: P2
milestone: MS-0018
depends: [ISS-jqcp]
created: 2026-12-08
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

Using the prioritized list from the independent architecture review (`ISS-jqcp`), split the
highest-ROI monolithic modules into cohesive submodules and remove any confirmed dead code without
changing runtime behavior.

When this issue closes:
- The production modules selected in `ISS-jqcp` are split into clean, cohesive submodules (pure move
  commits kept separate from any logic/dead-code cleanup, verified with `scripts/check-move.py`
  where applicable).
- Public APIs, on-disk/wire formats, and performance characteristics are unchanged, and the full
  closeout verification matrix passes.

