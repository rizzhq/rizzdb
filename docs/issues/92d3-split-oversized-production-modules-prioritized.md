---
id: ISS-92d3
title: "Split oversized production modules prioritized by the architecture review"
status: done
priority: P2
milestone: MS-0018
depends: [ISS-jqcp]
created: 2026-12-08
adrs: [ADR-0050]
closed: 2026-12-09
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

## Outcome

Executed all six user-approved pruning/simplification items (`PRUNE-1`–`PRUNE-6`) and all five
Tier-1 production module splits from [docs/reviews/architecture-review-2026-12.md](../reviews/architecture-review-2026-12.md),
keeping pruning/feature changes separate from pure structural moves:

### 1. Pruning & simplification (`aabd63c`, `77134bd`)
- **`PRUNE-1` (`AppendOnlyColumnar` removed):** Deleted `crates/rizzdb-txn/src/columnar.rs`,
  `crates/rizzdb-txn/tests/diff/columnar.rs`, `TestHooks::columnar_tables`, and its `xtask` /
  nextest wiring; migrated tests that needed a non-LSM authority to `TableStorage::Reference` /
  `column_primary_tables`.
- **`PRUNE-2` (`encoding::candidates` test-gated):** Gated `candidates`, `candidate_lengths`,
  `json_shredded_candidate`, and `text_bytes` in `rizzdb-lsm` behind `#[cfg(test)]`.
- **`PRUNE-3` (dead code removed):** Removed unused `_default_type` (`subquery.rs`), stale
  `#[allow(dead_code)]` on `Catalog::index_ready`, and unused `Entry::name` (`executor/pool.rs`).
- **`PRUNE-5` (legacy bench experiments removed):** Deleted `manifest_install.rs` and unreferenced
  P1–P3 experiments (`v2`, `v3`, `new-values`, `drop-column`, `column-scan`, `help-tail`) while
  preserving every standing `gce_startup.py` and `check-bench-plain.py` command.
- **`PRUNE-6` (optional `events` feature):** Made `rizzdb-events` an optional default-on Cargo
  feature (`events`) on `rizzdb`, enabled `features = ["events"]` on `rizzdb-demo-shop`, amended
  [ADR-0050](../adr/0050-minimal-runtime-dependency-surface-and-optional.md), and updated
  `README.md`.
- **Net LOC delta (`cargo xtask count-lines`):**
  - Before (`7943efd`): `130,738` production / `3,429` support / `98,621` test (`232,788` total)
  - After pruning (`aabd63c`): `129,809` production / `2,926` support / `98,065` test (**-2,320 net diff LOC**; `-929` prod, `-503` support, `-556` test)
  - After Tier-1 splits (`mod`/import headers): `130,067` production / `2,926` support / `98,065` test (**-1,730 total non-blank/non-comment LOC** vs. baseline)

### 2. Pure structural splits & `PRUNE-4`
- **`PRUNE-4` (`crates/rizzdb-txn/src/checkpoint_capture.rs`, 1,250 LOC):** Extracted
  `bulk_load.rs` (305 LOC); `checkpoint_capture.rs` is now 954 LOC.
- **`crates/rizzdb-lsm/src/encoding.rs` (5,396 LOC) → `encoding/`:** `mod.rs` (1,777), `decode.rs`
  (1,032), `select.rs` (956), `analyze.rs` (650), `fused.rs` (398), `for_pack.rs` (350),
  `json_shred.rs` (327) + existing `tests.rs` (2,710). Updated `tools/xtask/src/lint.rs`
  (`raw_parts_mut` confinement allowlist).
- **`crates/rizzdb-demo-shop/src/admin.rs` (4,435 LOC) → `admin/`:** `dashboard.rs` (1,003),
  `orders.rs` (741), `products.rs` (630), `inventory.rs` (628), `users.rs` (615), `storefront.rs`
  (596), `mod.rs` (310).
- **`crates/rizzdb-index/src/fts.rs` (3,144 LOC) → `fts/`:** `mod.rs` (1,197), `bulk.rs` (727),
  `disk.rs` (632), `tests.rs` (338, registered in `tools/xtask/src/count.rs`), `tokenize.rs` (289).
  Updated `scripts/records.py` structural ADR hints (`crates/rizzdb-index/src/fts/`,
  `crates/rizzdb-lsm/src/encoding/`) and `scripts/tests/records_test.py`.
- **`crates/rizzdb-query/src/plan.rs` (3,067 LOC) → `plan/`:** `mod.rs` (1,210), `ordered.rs`
  (861), `pk_keyset.rs` (532), `display.rs` (291), `bitmap.rs` (234).
- **`crates/rizzdb-query/src/facets.rs` (2,784 LOC) → `facets/`:** `sort_rows.rs` (1,083),
  `plan.rs` (804), `bitmap_exec.rs` (550), `mod.rs` (410).

### Verification
- `scripts/check-closeout.py --pre-push` (`fmt`, `clippy --all-targets`, `xtask`, `records check`,
  1,515/1,515 fast-tier tests), `cargo clippy --workspace --lib --bins -- -D warnings`,
  `XTASK_NO_CACHE=1 cargo xtask check-disallowed`, `cargo xtask count-lines`,
  `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` (default & `--all-features`),
  standalone `cargo check` (`rizzdb --no-default-features`, `rizzdb-demo-shop`, `rizzdb-otel`,
  `rizzdb-bench`), `scripts/check-bench-plain.py` (13/13 commands, `testing: off`), and
  `scripts/check-scripts.py` (including shellcheck) all pass locally.


