---
date: 2026-12-09
reviewer: architecture
status: triaged
scope: "workspace architecture, module boundaries, code health"
---

# Independent Architecture, Module-Boundary, and Code-Health Review (2026-12)

**Issue:** `ISS-jqcp` (`MS-0018`)  
**Date:** 2026-12-09  
**Scope:** Full workspace (~130.5k production LOC, 3.4k support LOC, 98.3k test LOC across 15 crates)
after the `MS-0014` / `MS-0017` / demo-tuning sprint (~40 issues). Written independently without
consulting prior reviews.

---

## Executive Summary

The core engine architecture is remarkably cohesive: strict crate layering (`rizzdb-core` →
`rizzdb-log` → `rizzdb-lsm` / `rizzdb-base` / `rizzdb-index` → `rizzdb-txn` → `rizzdb-query` →
`rizzdb`), `unsafe` confined solely to `crates/rizzdb-bench/src/peak.rs` (`ADR-0028`), clean
`EventStore` striped locking (`crates/rizzdb-events/src/lib.rs`), and deterministic `Executor`
work-stealing parallelism (`crates/rizzdb-txn/src/lsm/durable.rs`).

However, rapid feature growth left **two P0 safety/resource-bound defects** (both filed immediately),
**several clear subtraction/pruning candidates** (a legacy test-only authority, dead code, and
misplaced/duplicate helpers), **five oversized production monoliths** (`2.8k–5.4k LOC`), and
**one missing architectural ADR** (`ADR-0051`, backfilled in this issue) plus stale `README.md`
descriptions.

---

## 1. P0 Defects Found (Filed Immediately)

### F1 (P0, Data Safety) — Concurrent `Engine::backup` + direct-run `Engine::bulk_load` breaks `ADR-0040` (`ISS-q8k5`)
- **Evidence:**
  - `crates/rizzdb-txn/src/backup.rs:149–154`: `Engine::backup` acquires `hold = manifest.hold()`
    (pinning manifest `M_0` at `checkpoint_ts = t0`), then seals the WAL (`seal_for_backup()`,
    returning `backup_ts = T`), assuming every state change in `(t0, T]` is present in the WAL.
  - `crates/rizzdb-txn/src/checkpoint_capture.rs:986–1205`: Direct-run `Engine::bulk_load` installs
    deep `LEVELS - 1` runs directly in manifest `M_1` (`checkpoint_ts = t0 + 1`) and advances the
    WAL via `Durable::advance_for_bulk_load` (`crates/rizzdb-log/src/lib.rs:180–192`,
    `self.wal.advance_to(load_ts)`) **without writing a WAL record** and **without checking for
    active manifest holds**.
- **Failure mode:** If direct `bulk_load` completes between `BackupPoint::Held` and
  `BackupPoint::Sealed`, the exported backup pairs `M_0` (which has no runs for the bulk-loaded
  table) with WAL segments sealed at `T >= t0 + 1` that have no WAL frame for `t0 + 1`. Restoring
  the backup either fails recovery with a WAL gap or silently drops the bulk-loaded data.
- **Root cause:** Direct-run `bulk_load` was the sole WAL-bypassing write path added without
  amending `ADR-0002` / `ADR-0040` (`ADR-0051` now documents this contract).
- **Recommended fix (`ISS-q8k5`):** Check active manifest holds under the manifest lock (and fall
  back to WAL-logged `bulk_load_batched` when any hold is active) or serialize `backup` steps 2–3
  under `bulk_gate.read()`. Add a deterministic `BackupPoint::Held` regression test.

### F2 (P0, Resource Bound) — `SparseGroups::fold` bypasses `QueryMemoryPool` during scan (`ISS-5j6j`)
- **Evidence:**
  - `crates/rizzdb-query/src/aggregate.rs:343–518`: `SparseGroups::fold` (1-key wide-span `Int64`
    `GROUP BY` with `COUNT`/`SUM`/`AVG`) allocates and doubles `SparseSlot0`/`SparseSlot1`/
    `SparseSlot2` tables and `SparseGroups::Many` maps across the entire scan with **zero calls to
    `crate::budget::charge(...)`**.
  - Streaming callers (`exec.rs:743–745`, `vec_expr.rs:1738–1740`) call `crate::budget::check()?`
    every batch, but see `0` bytes charged until `finish_sparse_columns()`
    (`aggregate.rs:1819,1848,1903,1983`) runs **after** the entire table has been folded in RAM.
  - Additionally, `Aggregator::new_group` (`aggregate.rs:775`) charges a fixed `GROUP_BYTES` per
    group without charging `Text` key payload bytes (`s.len()`), unlike `distinct.rs:830` which
    charges `VALUE_BYTES + s.len()`.
- **Failure mode:** A high-cardinality wide-span integer `GROUP BY` (or long-string `GROUP BY`)
  under a tight `QueryMemoryPool` can allocate hundreds of MiB and OOM-kill a 512 MiB container
  before `QueryMemoryPool::run`'s trailing `check()?` rejects it.
- **Recommended fix (`ISS-5j6j`):** Charge `crate::budget` incrementally when `SparseGroups`
  grows or inserts new groups (and charge `Text` key lengths in `Aggregator`), with regression
  tests proving early abort with `Error::MemoryBudgetExceeded`.

---

## 2. Explicit "Delete / Prune" Candidate List (For User Decision)

These items are **proposed removals** to review with the user before executing in `ISS-92d3` (or
dedicated cleanup issues):

| ID | Target | Size / Cost | Why remove / simplify | Risk |
| --- | --- | --- | --- | --- |
| **PRUNE-1** | `AppendOnlyColumnar` (`crates/rizzdb-txn/src/columnar.rs`, `tests/diff/columnar.rs`, `TestHooks::columnar_tables` hooks in `config.rs`/`open.rs`/`ddl.rs`) | ~1,100 LOC across src + tests | Early P1 insert-only, non-persisted dummy authority built to validate storage traits before `RowStorage::Column` (`ADR-0015`) existed. We now have 3 real authorities (`Reference`, `Lsm`, `Column`); maintaining a 4th test-only authority on every storage trait edit is pure drag. | Low (test-only; check if any trait test relies exclusively on `supports_updates == false`) |
| **PRUNE-2** | `fn candidates` in production `crates/rizzdb-lsm/src/encoding.rs:4761–4929` | ~170 LOC in prod build | Replaced in production by `choose_best_encoding` (Analyze-then-Encode, `ISS-tcj1`), now called only by `candidate_lengths` in tests. Gate behind `#[cfg(test)]` (or move to `encoding/tests.rs`) so production builds do not carry duplicate codec-materialization code. | Very low |
| **PRUNE-3** | Confirmed `#[allow(dead_code)]` items: `subquery.rs:1698` (`_default_type`), `catalog.rs:196` (`Catalog::index_ready`), `executor/pool.rs:71` (`Entry::name`) | ~25 LOC | `_default_type` is completely dead; verify and delete `index_ready` if unused; either surface `Entry::name` in debug/metrics or remove the unused field. | Very low |
| **PRUNE-4** | `bulk_load` inside `crates/rizzdb-txn/src/checkpoint_capture.rs:986–1230` | ~250 LOC misplaced | `bulk_load` is a distinct write path, not checkpoint capture. Move to `crates/rizzdb-txn/src/bulk_load.rs` (pure structural move in `ISS-92d3`). | Very low |
| **PRUNE-5** | Obsolete one-off P1–P3 experiment runners in `crates/rizzdb-bench/src/` (`experiments.rs` 3,892 LOC, `ltm.rs` 1,552 LOC, `scan_costs.rs` 1,013 LOC) | Up to ~4–6k LOC | Audit against `scripts/bench/gce_startup.py` and `docs/experiments/`; prune historical one-off experiments that are no longer part of the standing benchmark matrix. | Low (confirm with user before deleting any subcommand) |
| **PRUNE-6** *(optional)* | `crates/rizzdb/Cargo.toml` unconditional `rizzdb-events` dependency | 1 internal crate re-exported at `rizzdb::events` | `rizzdb` depends on `rizzdb-events` solely for `pub use rizzdb_events as events;`. Putting it behind a default-on `events` feature (like `tls`, `ADR-0050`) lets SQL-only embedders skip `rizzdb-events`. | Low (optional) |

---

## 3. Crate & Module Boundaries (Feeds `ISS-92d3`)

### What is healthy (do NOT churn)
- **Workspace dependency DAG:** Clean, acyclic, enforced by `cargo xtask check-disallowed`
  (`ADR-0041`). No inverted dependencies; `rizzdb-core` has zero internal deps.
- **Concurrency & durability seams:** `EventStore` striped locks (`crates/rizzdb-events/src/lib.rs`)
  acquire stripes in strictly ascending bit order (`trailing_zeros`, `mask &= mask - 1`), never
  hold `cache` across stripes or commits, and update `cache` only after `tx.commit()?`.
  `bulk_load_write` (`crates/rizzdb-txn/src/lsm/durable.rs`) bounds in-flight worker groups to
  `workers.min(4)` with a work-stealing fallback mutex so `SimExecutor` / 0-worker configs cannot
  deadlock.
- **`unsafe` hygiene:** Still confined exclusively to `crates/rizzdb-bench/src/peak.rs`
  (`ADR-0028`).
- **Acceptable complexity (keep cohesive, do not fragment):**
  - `crates/rizzdb-query/src/sql/vec_expr.rs` (1,866 LOC): clean, focused vectorized evaluator with
    clear fallback seam to row-level `expr_eval.rs`.
  - `crates/rizzdb-txn/src/reference.rs` (1,728 LOC): self-contained differential oracle.
  - `crates/rizzdb-events/src/lib.rs` (1,362 LOC): single-file crate with tight lock invariants.
- **Minor architectural note (keep in mind for future scaling):** `bulk_load_write` accumulates
  all `(Key, u64)` pairs in a `Vec` in RAM before writing the `Keys` LSM run (~40 MiB per 1M
  rows) — fine at current scales, would need external merge-sort if loading 100M+ rows on small
  containers.

### Prioritized production monolith splits (`ISS-92d3`)

**Tier 1 — Highest ROI (recommended for `ISS-92d3`):**
1. **`crates/rizzdb-lsm/src/encoding.rs` (5,391 LOC):** Single largest production file; mixes
   bitpacking, 9 chunk codecs, decode/gather/select, `FusedCheck` zone pruning, `JsonShredded`,
   and Analyze-then-Encode. Split into `encoding/{mod.rs, for_pack.rs, decode.rs, fused.rs,
   json_shred.rs, analyze.rs}` (keeping existing `encoding/tests.rs`).
2. **`crates/rizzdb-demo-shop/src/admin.rs` (4,435 LOC):** Monolithic domain file holding customer
   cart/reviews AND every admin endpoint (users, orders, inventory, shipments, reviews, products,
   analytics, dashboard). Split into `admin/{mod.rs, storefront.rs, users.rs, orders.rs,
   inventory.rs, products.rs, dashboard.rs}`.
3. **`crates/rizzdb-index/src/fts.rs` (3,144 LOC):** Mixes tokenization/stemming, v3 lazy disk
   segment I/O & cache, parallel bulk arena builder, and BM25 search/typo fallback. Split into
   `fts/{mod.rs, tokenize.rs, disk.rs, bulk.rs, search.rs}`.
4. **`crates/rizzdb-query/src/plan.rs` (3,067 LOC) & `facets.rs` (2,784 LOC):** Split `plan.rs`
   into `plan/{mod.rs, cost.rs, bitmap.rs, ordered.rs}` and `facets.rs` into
   `facets/{mod.rs, bitmap_exec.rs, sort_rows.rs}`.
5. **`crates/rizzdb-txn/src/checkpoint_capture.rs` (1,231 LOC):** Extract `bulk_load.rs` (~250
   LOC) cleanly out of `checkpoint_capture.rs`.

**Tier 2 — Secondary (easy wins or follow-up):**
- `crates/rizzdb-log/src/wal.rs` (3,449 LOC) & `codec.rs` (2,544 LOC): Large portions (~1.5–1.9k
  LOC in `wal.rs`) are inline `#[cfg(test)] mod tests`; extracting inline tests into sibling
  `*_tests.rs` files immediately cuts production files in half with zero logic churn.
- `crates/rizzdb-query/src/sql/expr_eval.rs` (2,531 LOC) and `aggregate.rs` (2,168 LOC —
  `SparseGroups` / `DenseGroups` cleanly separable from `Aggregator`).

---

## 4. ADR & `README.md` Sync (Completed in `ISS-jqcp`)

Audited all significant decisions since `ADR-0046`:
- **Already covered:** `ADR-0029` (amended for `ISS-0134` per-column `DESC` indexes and `ISS-0136`
  Format 3 LZ4/prefix index runs), `ADR-0034` (amended for `ISS-0135` RLE/FSST/DICT_FSST and
  `ISS-0168` `JsonShredded`), `ADR-0048` (amended for `ISS-0171` disk-served Preact assets),
  `ADR-0049` (JSON dynamic subcolumns, SQL path expressions, JSON path indexes), `ADR-0050`
  (minimal runtime dependencies & optional `tls`).
- **Backfilled in `ISS-jqcp`:**
  - **`ADR-0051`:** Direct-run `Engine::bulk_load` and `Executor`-based parallel row-group encoding
    and bulk index builds (`ISS-tnbh`, `ISS-tcj1`), with dated amendments + `amended-by: [ADR-0051]`
    on **`ADR-0002`** (WAL-bypass exception) and **`ADR-0040`** (online backup hold coordination).
  - **`ADR-0034` amendment (`2026-12-09`):** Analyze-then-Encode selector (`ISS-tcj1`) and
    low-cardinality FSST skip heuristic (`ISS-4paf`).
- **`README.md` updated in `ISS-jqcp`:** Added dynamic JSON subcolumns & JSON path indexing
  (`ADR-0049`), typed column compression codecs (`ADR-0034`), per-column `DESC` ordered indexes
  (`ADR-0029`), direct-run `bulk_load` & parallel encoding (`ADR-0051`), optional `tls` feature
  (`ADR-0050`), disk-served Preact UI assets (`ADR-0048`), and `rizzdb-sqlbench`.

## Triage

Triaged and executed in `MS-0018` and `MS-0019`.
