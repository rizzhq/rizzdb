---
id: ISS-wwe3
title: "Full-text index as segments with 64-bit row identity"
status: done
priority: P1
milestone: MS-0040
depends: [ISS-kjhz]
created: 2026-12-15
adrs: [ADR-0083]
closed: 2026-12-18
---

# ISS-wwe3 — Full-text index as segments with 64-bit row identity

## Goal

Move the full-text index to segments (term dictionary, postings, document lengths, deleted bitmap) with BM25 statistics summed over segments and 64-bit row identity; remove the 1 GiB file cap and the silent table-scan fallback. Gate: `fts-probe` within 10% and relevance parity unchanged.

## Outcome

- Implemented manifest-registered segmented full-text indexes (`IndexSegmentFamily::Fulltext = 2`) with full 64-bit `RowId` identity (`crates/rizzdb-index/src/segment/fulltext/{mod.rs,format.rs,eval.rs}`): 128-term front-coded CRC-32C dictionary blocks with 1024-bit Bloom filters, lazy cached `PostingList64` and `PositionList64` blobs, chunked `DocLenBlock::{Dense,Sparse}` with 128-doc `sub_min_dl` Block-Max WAND bounds, O(1)-cloneable `FtsDelta`, spilling parallel/streaming base builders, uncached k-way `merge_fts_segments`, and deferred handle-close retirement (`ADR-0036`).
- Wired `FtsStore` (`crates/rizzdb-txn/src/fts.rs`) into commits (`CommitGuard::defer_drop`), checkpoints, background flush/merge maintenance, online backup, crash WAL-tail recovery, P3 corruption recovery, and LSM GC horizon coordination; removed the 1 GiB file cap and silent table-scan fallback (`Error::NotCovered` when dropped or unbuilt).
- Fixed a concurrency race caught by Shuttle in `checkpoint_capture.rs` (filtering indexes/tables already dropped at `header.visible_ts` from checkpoint staging outside `CommitSection` so a single `ManifestEdit` never combines `Flush` + `Remove` for the same index, plus running post-commit `cleanup()` for deferred-retire readers) and resolved all 7 findings from an independent adversarial review.
- Amended `ADR-0083` to record the segmented full-text format and contracts.
- Verified: `./scripts/check-closeout.py --pre-push` (13/13: 1596/1596 nextest, 13/13 shuttle, 8/8 bench bins, clippy, rustdoc, experimental, loom, xtask), `./scripts/check-closeout.py --differentials` (313/313), `CRASH_CAMPAIGN_SEEDS=2 ./scripts/crash-campaign.py` (12/12 across Reference/Lsm/Column × 0/50% async with `IndexVsScanOracle`), and release `rizzdb-experiment fts-probe` (41.5 KiB resident FTS memory at 50k rows / 32,178 terms, 3.20 MiB `.seg`, 0.092 ms rare single, 0.132 ms 10k-hit broad WAND, 0.074 ms FTS+facets).

