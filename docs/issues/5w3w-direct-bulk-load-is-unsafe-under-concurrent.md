---
id: ISS-5w3w
title: "Direct bulk_load is unsafe under concurrent writers: duplicate primary keys, lost commits after a crash"
status: done
priority: P0
milestone: MS-0019
depends: []
split-from: ISS-w2e6
created: 2026-12-09
adrs: [ADR-0051]
closed: 2026-12-09
---

# ISS-5w3w — Direct bulk_load is unsafe under concurrent writers: duplicate primary keys, lost commits after a crash

## Goal

The direct-run `bulk_load` path (ADR-0051) breaks two invariants ([the review](../reviews/2026-12-09-fable.md), findings A1 to A4).

- **A1, reproduced:** it does not record its rows in the conflict table, so a transaction that
  began before the load inserts a loaded key and commits: two live rows with one primary key
  (`COUNT(*)` 101 after a load of 100 and one insert; row and column storage).
- **A2, reproduced with a widened window:** it raises every other table's `replay_from` to
  `load_ts` although a commit between that table's freeze and the checkpoint capture is kept in
  the WAL; after a crash that acknowledged commit is gone (80 of 120 runs with a 20 ms window,
  0 of 1,500 without).
- **A3, from the code:** `next_sequence == 0` is checked, then stored blindly, while
  `Txn::insert` allocates lock-free: a `RowId` collision.
- **A4:** a load fails with `WriteConflict` on any concurrent commit, after consuming its rows.

When this closes: a load racing writers of the same and of other tables, with a crash at any
point, keeps primary keys unique and every acknowledged commit; a differential test with
concurrent writers and crashes proves it. Until then every `bulk_load` takes the batched path.

## Outcome

Hardened the direct-run `Engine::bulk_load` path (`ADR-0051` amended) across all four findings:

- **A1 (conflict horizon):** added `Entry::BulkLoad(TableId)` and `ConflictTable::record_bulk_load` / `table_bulk_loaded_after` (pruned at `conflict_horizon` and mirrored in `commit.rs`'s debug cross-check) so any pre-load transaction writing to a direct-bulk-loaded table aborts with `WriteConflict` instead of inserting duplicate primary keys.
- **A2 (`replay_from` crash safety):** both the pre-check and the exclusive `bulk_gate` + `manifest` check now require `previous.checkpoint_ts == t0`, all live other tables present in `previous.tables`, and every other table entry's `replay_from() == t0` before emitting `RaiseReplayFrom`, preventing any WAL-only commit from being skipped on crash recovery.
- **A3 (atomic sequence reservation & ranked lock):** added `locks::rank::BULK_GATE` (4, strictly between `MAINTENANCE` and `COMMIT`/`MANIFEST`), switched `CommitPipeline::bulk_gate` to `rizzdb_base::sync::RwLock`, added `LsmAuthority::try_claim_bulk_sequence` (CAS `0 -> count` before `manifest.install_edit`), and changed `install_bulk_load` to use `fetch_max` on `next_sequence` and `committed_next`.
- **A4 (transparent fallback without iterator loss):** when a concurrent commit, backup hold, lagging `replay_from`, or sequence allocation races during `bulk_load_write`, `bulk_load` releases locks, streams the already-validated rows out of the staged `Rows` runs (`LsmAuthority::read_bulk_rows`) into WAL-logged 5,000-row MVCC batches, and retires the unused temporary files.
- **Verification:** added `ConflictTable::direct_bulk_load_horizon_and_prune` and `crates/rizzdb-txn/tests/fast/bulk_load.rs` covering A1–A4 in both row and column storage plus `bulk_load_concurrent_writers_and_crash_differential`; all 16 `rizzdb-base` tests, 856 affected CI tests, and 40/40 `rizzdb-txn` loom models pass.
