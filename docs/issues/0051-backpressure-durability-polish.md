---
id: ISS-0051
title: "Backpressure & durability polish"
status: done
priority: P2
milestone: MS-0009
depends: [ISS-0039, ISS-0043]
split-from: ISS-0043
created: 2026-12-03
adrs: [ADR-0014, ADR-0017, ADR-0030]
closed: 2026-12-10
---

# ISS-0051 — Backpressure & durability polish

## Goal

- Slowdown stage before `WriteStalled`, durable failure state for failed ordered-index builds,
  long-snapshot GC/dirty-set handling.

## Behavior

1. **Slowdown stage & stalled-tree compaction priority (`ADR-0014`):**
   - Add `LsmConfig::l0_slowdown` (default `8`, clamped into `(l0_trigger, l0_stop]`) and
     `LsmConfig::slowdown_max_delay` (default `2 ms`).
   - Before entering a full write stall (`l0_stop`, `max_frozen`, or `> effective_write_buffer_bytes`),
     `EngineInner::admit_storage` detects proportional slowdown pressure when:
     - any compactable tree of the target table has `l0_runs` in `[l0_slowdown, l0_stop)`,
     - the target table has `frozen + 1 == max_frozen` (`max_frozen >= 2`) and
       `active_bytes >= memtable_bytes / 2`, or
     - engine-wide non-corrupt memtable + backfill bytes exceed `3 / 4` of
       `effective_write_buffer_bytes`.
   - On slowdown, `admit_storage` increments `LsmStats::slowdowns`, wakes the pressured table's
     `StorageTask`, and — when concurrent background workers are active and the target job is not
     parked in error backoff — paces the writer up to the proportional delay on `StorageProgress`
     via the `Clock` seam (waking early as soon as background progress clears the slowdown, and
     recording elapsed time in `LsmStats::slowdown_nanos`).
   - Order compaction tree stepping (`LsmAuthority::compaction_trees`) and `StorageView::l0_full`
     by L0 pressure (`>= l0_stop`, then `>= l0_slowdown`, then `>= l0_trigger`, sorted by L0 run
     count descending and tie-broken by list order) so stalled or slowed secondary/key trees are
     compacted ahead of deep `L1+` compactions on unpressured trees.

2. **Durable failure state for failed ordered-index builds (`ADR-0030`):**
   - Add `CatalogChange::IndexFailed { index, reason }` (WAL / `.sys` catalog change tag `10`) and
     `Error::IndexBuildFailed { index, reason }`.
   - When an online ordered-index build hits a permanent non-retryable error (excluding concurrent
     `UnknownIndex` / `UnknownTable` drops), commit `CatalogChange::IndexFailed` in a drained DDL
     section, detaching the failed index tree from the table authority (`ApplySink::index_dropped`
     and excluding failed indexes from `Catalog::ordered_indexes_of`) so subsequent table writes do
     not accumulate uncompactable index deltas.
   - Across checkpoints, crashes, and `Engine::open`, `start_index_builds` skips durably failed
     indexes instead of restarting the failing build; `wait_index_ready` immediately returns the
     failure (`Error::IndexBuildFailed` after reopen, exact `Error` in-session); reads report
     `NotCovered` so queries fall back to the table; and `drop_index` remains valid to remove the
     failed index definition and release its name and `ColumnInUse`.

3. **Long-snapshot GC & bitmap dirty-set handling (`ADR-0017`):**
   - Maintain exact subtree counts in `PMap` so `PositionRoot::dirty_by_ts` answers range counts
     in `(horizons.version, horizons.conflict]` in `O(log |D|)` without scanning `D`.
   - Include bitmap-index dirty-set memory retained in `(horizons.version, horizons.conflict]`
     (`DIRTY_ROW_BYTES` per dirty position-row entry) in `EngineInner::retained_bytes` and
     `RetentionStats::retained_bytes`, allowing `gc()` to revoke old read-only horizon holders
     past `PinPolicy::read_only_guarantee` when dirty-set growth pushes total retained bytes over
     `retention_budget` (including `INSERT`-only workloads with zero superseded row versions).
   - Track per-position `pruned_through` on `IndexShared` (reset on rebuild/disconnect) so
     `maintain_index` and `prune_indexes` do not spin in `size_prunes`, re-read LSM version chains,
     or acquire `CommitSection` when `version_horizon` has not advanced past an already-pruned
     point.
   - Add `EngineConfig::max_index_dirty_bytes` (default `64 MiB`): when a protected snapshot
     holds `version_horizon` and an attached bitmap index's dirty-set footprint still exceeds
     `max_index_dirty_bytes` after pruning at `version_horizon`, shed `D` incrementally by pruning
     all positions of that index up to `visible_ts` (raising `IndexRoot::lower` and incrementing
     `IndexStats::dirty_shed_prunes`) so memory stays bounded while the protected snapshot stays
     unrevoked and falls back cleanly to the table authority.

## Tests

- Unit & fast integration tests in `rizzdb-txn`:
  - L0, frozen-memtable, and write-buffer slowdown detection, `SimClock`-driven `slowdowns` /
    `slowdown_nanos` pacing + early wake on flush/compaction progress, and stalled/slowed secondary
    tree priority ahead of an in-progress `Tree::Rows` deep compaction.
  - Permanent ordered-index build failure (`StorageCorrupted`) persisting `CatalogChange::IndexFailed`
    across WAL replay and checkpoint reopen: build does not restart on `Engine::open`, table writes
    proceed without index-tree growth, `wait_index_ready` returns `Error::IndexBuildFailed`
    immediately after reopen, and `drop_index` cleans up the failed index and unblocks `drop_column`.
  - WAL / `.sys` codec round-trip and catalog lifecycle validation tests for `CatalogChange::IndexFailed`.
  - Long-snapshot bitmap dirty-set tests: stationary held horizon performs zero redundant
    `size_prunes` on repeated `maintain()` / `gc()`; `INSERT`-only dirty-set growth revokes an
    expired-guarantee read-only snapshot via `retention_budget` and drains `D` to `0`; protected
    read-only snapshot exceeding `max_index_dirty_bytes` sheds `D` by advancing `IndexRoot::lower`
    (`dirty_shed_prunes > 0`) without revoking the protected snapshot while keeping fresh queries
    index-covered and old-snapshot queries exact via table fallback.

## Outcome

- **Proportional slowdown stage & compaction tree priority (`ADR-0014`):** Added `LsmConfig::l0_slowdown` (`8`) and `LsmConfig::slowdown_max_delay` (`2 ms`), `LsmStats::{slowdowns, slowdown_nanos}`, non-blocking backoff checks (`try_flush_retry_at` / `try_compaction_retry_at`), `ADR-0037` `level0_rule`-gated L0 slowdown detection, proportional `Clock`-seam pacing on `StorageProgress` (`wait_unchanged -> bool`), and L0-pressure-ordered compaction stepping (`LsmAuthority::compaction_trees`, `StorageView::l0_full`) so stalled/slowed secondary and key trees compact ahead of unpressured `Tree::Rows` deep compactions.
- **Durable failure state for ordered-index builds (`ADR-0030`):** Added `CatalogChange::IndexFailed { index, reason }` (tag `10`) and `Error::IndexBuildFailed { index, reason }`, detaching the failed ordered-index tree in a drained DDL section and publishing `build_failures` atomically with `CatalogChange::IndexFailed` (and clearing stale `build_failures` on same-session `drop_index`, `drop_table`, and `truncate_table`, while omitting failed indexes from recreated `truncate_table` indexes). Recovery detaches any leftover tree of a failed index, `start_index_builds` skips durably failed indexes across WAL and checkpoint reopens, `wait_index_ready` immediately surfaces `Error::IndexBuildFailed`, reads report `NotCovered`, and `drop_index` releases the name and `ColumnInUse`.
- **Long-snapshot GC & bitmap dirty-set handling (`ADR-0017`):** Maintained exact subtree counts in `PMap` (`PMap::count_le`) for `O(log |D|)` dirty-set range counting in `(horizons.version, horizons.conflict]` (`EngineInner::index_dirty_retained_bytes`, enabling `retention_budget` revocation on `INSERT`-only workloads), added per-position `IndexShared::pruned_through` watermarks to prevent stationary-horizon `size_prunes` spinning, and added `EngineConfig::max_index_dirty_bytes` (`64 MiB`) + `IndexStats::dirty_shed_prunes` (pruning at live `horizons.version` first, deferring to `StorageTask::Gc` for revocable expired-guarantee holders over `retention_budget`, and shedding `D` up to `visible_ts` under protected snapshots).
