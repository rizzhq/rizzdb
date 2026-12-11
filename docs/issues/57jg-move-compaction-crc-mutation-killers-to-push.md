---
id: ISS-57jg
title: "Move compaction/CRC mutation killers to push gate, widen SQL differentials past 512 rows, and fix doc drift"
status: planned
priority: P1
milestone: MS-0021
depends: []
created: 2026-12-11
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
