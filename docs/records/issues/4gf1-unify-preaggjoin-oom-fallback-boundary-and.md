---
id: IS-4gf1
title: "Unify PreAggJoin OOM fallback boundary and refresh conflict horizon under ResidentMeta pressure"
status: done
priority: P1
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-4gf1 — Unify PreAggJoin OOM fallback boundary and refresh conflict horizon under ResidentMeta pressure

## Goal

Fix two systemic memory-budget failures surfaced by `nightly.yml`:

1. `spill_equivalence_matches_in_memory_and_leaks_zero_resources` (seed `2825464288657527248`)
   failed with `MemoryBudgetExceeded { used: 459088, budget: 458752 }` on a `PreAggJoin` query
   because `PreAggJoin::match_dim_rows` and `run_reagg`'s `AggState::push` called hard
   `Reservation::grow` (which permanently latches `Statement::account.exceeded`), poisoning the
   statement even when `PreAggJoin` fell back to Grace hash join + spilled `HashAggregate`.
2. `slow_a_help_checkpoint_writes_no_representation_file` failed with
   `MemoryBudgetExceeded { used: 1050016, budget: 1048576 }` because `ConflictTable` accumulated
   `286 KiB` under `ResidentMeta` while `conflict_horizon` remained stale (`0`) under
   `Maintenance::Manual` (and between background GC ticks), causing `pressure_scaled_prune_budget`
   to scale up pruning 16× against an unadvanced horizon.

Eliminate both defect classes at their shared boundaries with permanent regression tests.

## References

- `refs/datafusion/datafusion/execution/src/memory_pool/mod.rs` (non-poisoning soft reservations
  for spill/fallback operators).
- `docs/records/adr/0017-snapshot-retention.md` & `docs/records/adr/0080-query-resources.md`.

## Outcome

1. **Non-latching speculative fallback boundary (`rizzdb-exec`):**
   - Added `SoftResources<'a>` in `crates/rizzdb-exec/src/ctx.rs`, routing `Resources::reserve`
     through `try_reserve` so speculative pre-emit operators never latch `Statement::account.exceeded`.
   - Unified `PreAggJoin::try_run` through `try_run_speculative` (`crates/rizzdb-exec/src/pre_agg_join/mod.rs`),
     evaluated `prescan_dim` filters and Stage-2 `match_dim_rows` under `SoftResources`, routed
     `run_reagg`'s `AggState::push` through the shared `pub(crate) SoftCharge` from `aggregate.rs`,
     and added per-batch remaining-headroom fallback before pulling subsequent Stage-1 batches.
2. **Pressure-triggered `conflict_horizon` refresh (`rizzdb-txn`):**
   - Updated the single shared `pressure_scaled_prune_budget` authority (`crates/rizzdb-txn/src/txn/commit.rs`,
     used across normal, chunked, and DDL commits) to perform an O(1) non-expiring
     `SnapshotRegistry::current_horizons(&engine.commit.visible_ts).conflict` refresh via
     `fetch_max` whenever `ConflictTable` exceeds half the `ResidentMeta` share or `ResidentMeta`
     is over share.
   - Updated `storage_policy::memory_budget_accounts_key_log_drop_table_conflicts_indexes_and_trims_block_cache`
     to hold an actual read-write pin (`e.begin()`) when testing pinned-horizon conflict pressure.
3. **Verification & permanent regression tests:**
   - Added `conflict_table_refreshes_horizon_under_resident_meta_pressure_without_gc`
     (`crates/rizzdb-txn/tests/fast/storage_policy.rs`) and
     `pre_agg_join_stage2_oom_falls_back_without_latching_statement`
     (`crates/rizzdb-query/tests/fast/sql/pre_agg_join_and_blob_oracle.rs`).
   - Verified both original `nightly.yml` reproducers pass locally:
     `RIZZDB_SEED=2825464288657527248` `spill_equivalence_matches_in_memory_and_leaks_zero_resources`
     and `slow_a_help_checkpoint_writes_no_representation_file`, plus `scripts/check-closeout.py --pre-push`.
