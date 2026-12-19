---
id: ISS-jxpv
title: "Preserve probe headroom in hash join spill and fix column/lsm-tiny test sizing"
status: done
priority: P1
milestone: MS-0041
depends: []
created: 2026-12-19
closed: 2026-12-19
---

# ISS-jxpv — Preserve probe headroom in hash join spill and fix column/lsm-tiny test sizing

## Goal

Hosted `nightly.yml` run `50408333953` passed `full`, `blackbox`, `ltm-oracle`, `differentials`, `fuzz-smoke`, `macos-smoke`, `orm-compat`, `pg-compat`, and `pg-drivers`, leaving four failures across `storage-column` (`RIZZDB_STORAGE=column`) and `lsm-tiny` (`RIZZDB_LSM_TINY=1`):

1. **Hash join probe-headroom spill bug (`RIZZDB_STORAGE=column`):** `sql::spill::hash_join_spills_semi_anti_and_three_way` failed with `MemoryBudgetExceeded: 336924 bytes > 262144 bytes` on `SELECT l.id, l.pad FROM l WHERE EXISTS (SELECT 1 FROM r WHERE r.k = l.k AND r.score >= l.score)`. Building the narrow `(r.k, r.score)` hash table left less than `OUT_BATCH_BYTES` (`256 KiB`) of remaining budget, so when the wider probe side (`l.id, l.pad`) scanned its first batch, it tripped `MemoryBudgetExceeded` instead of spilling the join.
2. **Column dictionary-encoding test sizing (`RIZZDB_STORAGE=column`):**
   - `sql::spill::aggregate_spills_distinct_string_agg_and_ungrouped`: with 2,400 distinct `tag` values and smaller `Column::Dict` scan batches, ungrouped `COUNT(DISTINCT tag)` fit within the 384 KiB pool (+ 256 KiB free floor) without spilling.
   - `sql::spill::hash_join_spills_skewed_single_key_bnl`: `LENGTH(sk_r.pad) > 0` pushed down into the `sk_r` leaf filter, dropping `sk_r.pad` before the join so the narrow build side fit in memory under column storage.
3. **Format-2 dictionary compression under `RIZZDB_LSM_TINY=1`:** `sql::pk_pushdown::range_scans_stream_within_the_query_pool` inserted 8,000 identical `"w".repeat(400)` rows; under `LsmConfig::tiny()`, those flushed to Format-2 column runs and dictionary-compressed to ~72 KiB (`< 1 MiB` pool), so `SELECT pad FROM wide WHERE id BETWEEN 0 AND 7999` legitimately fit instead of tripping `MemoryBudgetExceeded`.

When closed, `HashJoin` reserves at least `OUT_BATCH_BYTES` of probe-side headroom before keeping a build side in memory, and all `storage-column` and `lsm-tiny` tests pass cleanly.

## Outcome

- **Hash join probe headroom (`crates/rizzdb-exec/src/join.rs`):** Updated both `Joined::open` and `GraceJoinStep::new` to require at least `scan_batch_headroom().max(OUT_BATCH_BYTES) + 8 KiB` of remaining query memory before keeping a hash join build side in memory under a bounded pool, spilling via Grace hash join otherwise.
- **Test sizing (`crates/rizzdb-query/tests/fast/sql/spill.rs`, `crates/rizzdb-query/tests/fast/sql/pk_pushdown.rs`):**
  - Increased `setup_events` distinct `tag` cardinality to 4,800 so ungrouped `COUNT(DISTINCT tag)` exceeds the 384 KiB pool (+ 256 KiB free floor) under both Row and Column storage.
  - Changed the skewed semi/anti-join residual predicate to `LENGTH(sk_r.pad) = LENGTH(sk_l.pad)` so `sk_r.pad` is carried into the join build side and exercises spilled BNL under both Row and Column storage.
  - Prefixed each `wide.pad` value with its `id` in `range_scans_stream_within_the_query_pool` so 8,000 rows genuinely occupy ~3.2 MiB even when flushed to Format-2 dictionary-encoded column runs under `RIZZDB_LSM_TINY=1`.
- **Verification:** Passed all 13 `sql::spill` + `pk_pushdown` tests across default, `RIZZDB_STORAGE=column`, and `RIZZDB_LSM_TINY=1` (39/39), full `--no-fail-fast` `RIZZDB_STORAGE=column` and `RIZZDB_LSM_TINY=1` sweeps across `rdeps(rizzdb-store)`, `scripts/check-closeout.py --pre-push`, and hosted `nightly.yml`.

