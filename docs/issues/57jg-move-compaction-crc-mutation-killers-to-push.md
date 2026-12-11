---
id: ISS-57jg
title: "Move compaction/CRC mutation killers to push gate, widen SQL differentials past 512 rows, and fix doc drift"
status: done
priority: P1
milestone: MS-0021
depends: []
created: 2026-12-11
closed: 2026-12-11
---

# ISS-57jg — Move compaction/CRC mutation killers to push gate, widen SQL differentials past 512 rows, and fix doc drift

## Goal

Address the verification and documentation drift gaps from
[2026-12-11-claude.md](../reviews/2026-12-11-claude.md) (Recommendations 2, 4, 6, 7):

1. **Push-gate mutation coverage:** promote the fast (0.3–2 s) directed LSM compaction GC and
   run-file CRC bit-flip tests into the `ci` push gate so resurrected tombstones and skipped CRCs
   cannot pass short CI.
2. **Wide-table SQL differential testing:** expand the randomized SQLite differential beyond its
   fixed 14–28-row schema to >512 and >4,096 rows with interleaved `CHECKPOINT` flushes and
   updates so dictionary-extra and 512-row `RANK_SLOTS` boundaries are continuously exercised.
3. **Stabilize `nightly.yml` and align docs:** investigate/eliminate recurring nightly failures,
   fix `slow_codes_decoded_by_blocks_equal_the_values` under `PROPTEST_CASES=256`, update stale
   headers in `docs/experiments/comparison-table.md`, and ensure README/records accurately reflect
   actual fuzzing and FTS scoring behavior.

## Outcome

- **Push-gate mutation coverage (`crates/rizzdb-lsm`):**
  - Added [`crates/rizzdb-lsm/tests/fast/compaction_gc.rs`](../../crates/rizzdb-lsm/tests/fast/compaction_gc.rs)
    (wired into `rizzdb-lsm::fast`) covering `CompactionPlan::at_base` range boundaries
    (`min_key <= key <= max_key`), non-base tombstone preservation without resurrecting deeper
    runs, base-level tombstone collection vs. above-horizon retention, `keep_tombstones` for
    building index trees (`ADR-0030`), and older-L0 tombstone preservation during `IntraL0`
    compactions (all three tests run in ~11–12 ms under `[profile.ci]`).
  - Added `block_and_meta_crc_bit_flips_are_rejected` in
    [`crates/rizzdb-lsm/tests/fast/run_format.rs`](../../crates/rizzdb-lsm/tests/fast/run_format.rs)
    testing single-bit flips in data-block CRC trailers, block payloads, meta regions, and
    re-signed footer `meta_crc` fields across both `Tree::Keys` and `Tree::Rows` (~12 ms under
    `[profile.ci]`).
- **Wide-table SQL differential testing (`crates/rizzdb-query`):**
  - Added `run_wide_table_differential_seed` in
    [`crates/rizzdb-query/tests/sql_oracle_harness/mod.rs`](../../crates/rizzdb-query/tests/sql_oracle_harness/mod.rs)
    and `wide_table_sql_differential_past_rank_and_chunk_boundaries` in
    [`crates/rizzdb-query/tests/diff/sql_oracle.rs`](../../crates/rizzdb-query/tests/diff/sql_oracle.rs),
    loading 4,500 rows across `RizzRow`, `RizzColumn`, `ScanOnlyReader`, and SQLite with
    interleaved `CHECKPOINT` flushes, post-checkpoint `UPDATE`/`DELETE`/`INSERT` mutations
    (populating `Dict::extra`), `COMPACT TABLE`, and targeted + randomized `GROUP BY` / `LIKE`
    queries crossing 512-row `RANK_SLOTS` and 4,096-row column-chunk boundaries.
- **Proptest & nightly stabilization + doc alignment:**
  - Updated `slow_codes_decoded_by_blocks_equal_the_values` in
    [`crates/rizzdb-lsm/src/encoding/tests/mod.rs`](../../crates/rizzdb-lsm/src/encoding/tests/mod.rs)
    to accept both `Encoding::Dict` and `Encoding::DictFsst` (both of which use `Data::DictText`
    and `decode_codes`) and cap distinct cardinality relative to row count; passes with
    `PROPTEST_CASES=256` in 2.9 s.
  - Verified recent `nightly.yml` failures (`fadvise` on macOS and `ordered_plans` bound) were
    resolved on `main` (`2b14dcc`, run `48696805066` green) and scheduled a fresh `nightly.yml`
    verification on the `MS-0021` closing commit.
  - Updated stale `"No figures yet"` and `"RizzDB has no SQL"` text in
    [`docs/experiments/comparison-table.md`](../experiments/comparison-table.md) while preserving
    the fixed Phase 28 protocol and recorded figures, and aligned
    [`README.md`](../../README.md) with actual FTS IDF-weighted tier scoring (`ISS-c0mf`),
    template-driven differentials, nightly `fuzz-smoke.py` mutation smoke, `loom` coverage, and
    `rizzdb-server` `SCRAM-SHA-256` defaults (`ADR-0055`).
- **Verification:** `scripts/check-closeout.py --fast` passed (1,390/1,390 `[profile.ci]` tests),
  `PROPTEST_CASES=256 cargo nextest run -p rizzdb-lsm --lib slow_codes_decoded_by_blocks_equal_the_values`
  passed, and release `rizzdb-query::diff sql_oracle` passed (3/3 including the wide-table test
  in 0.93 s).
