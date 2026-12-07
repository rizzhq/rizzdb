---
id: ISS-0140
title: "Lazy disk-backed FST term dictionary and posting blocks for sub-5ms FTS open"
status: done
priority: P1
milestone: MS-0015
depends: []
created: 2026-12-07
closed: 2026-12-07
adrs: [ADR-0046]
---

# ISS-0140 — Lazy disk-backed FST term dictionary and posting blocks for sub-5ms FTS open

## Goal

- In Probe A ([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)), opening a 200k-doc
  database with one `.fts` index (`8.15 MiB`, 33.6k terms) takes `102.0 ms` on RizzDB vs `1.29 ms`
  on Tantivy (79× slower) and `1.19 ms` on SQLite FTS5; at 1M docs on Cloud Run this adds hundreds
  of ms to cold start.
- Root cause: `FtsIndex::decode_with_ts` (`crates/rizzdb-index/src/fts.rs:422`) eagerly reads and
  deserializes every term and roaring bitmap into a heap `BTreeMap` at database open, and
  `encode_with_ts` rewrites the entire file on checkpoint.
- Reference: `refs/tantivy/src/postings/block_segment_postings.rs`, `refs/tantivy/src/postings/skip.rs`,
  `refs/tantivy/src/directory/`.
- When closed: persisted FTS segments store a compact sorted term dictionary / FST with byte
  offsets to posting lists loaded lazily on query (cached in the block/FTS cache) plus a small
  in-memory delta for recent commits; `open_ms` at 200k docs drops from `102 ms` to `<5 ms`.

## Outcome

- Implemented `.fts` format v3 (`RZFTS003`) in `crates/rizzdb-index/src/fts.rs`:
  - Compact in-memory `PostingSet` (`One(u32)` vs `Many(RoaringBitmap)`) eliminates per-term
    `RoaringBitmap` allocations for singleton terms during build and live deltas.
  - Single-pass append-only streaming persistence (`FtsIndex::write_with_ts`) writes: 12-byte
    header, CRC32C-checked dense `doc_lengths`, interleaved CRC32C-checked non-singleton roaring
    postings and 128-term front-coded dictionary blocks (with singleton postings inlined as a
    4-byte `doc_id` directly inside the dictionary entry — zero posting-section bytes and zero
    extra disk reads), a CRC32C-checked sparse block index (`O(vocab / 128)`), and a 76-byte
    CRC32C-checked footer at EOF.
  - `FtsIndex::open_reader(file, Box<dyn VfsReadFile>)` reads only the header, footer,
    `doc_lengths`, and sparse block index at open; dictionary blocks (bounded cache: 64 blocks)
    and posting bitmaps (bounded cache: 256 entries / 8 MiB) load lazily on query.
  - Live mutations write to a small in-memory delta + `tombstones` bitmap overlaid on the
    immutable disk base and stream-merged on checkpoint.
  - Large-vocabulary typo fallback (`> 4,096` terms) probes exact ASCII edit-distance-1
    candidates against the sparse index instead of scanning all dictionary blocks.
- Wired `FtsIndex::open_reader` and streaming `FtsIndex::write_with_ts` (plus immediate swap from
  in-memory build/delta to lazy disk-backed reader) in `crates/rizzdb-txn/src/fts.rs`.
- Removed `.fts` files from full-file startup read-ahead in `crates/rizzdb-demo-shop/src/prefetch.rs`
  so OS page cache stays bounded in 512 MiB containers.
- Measured on release `rizzdb-demo-shop --scale 1m` (1,000,000 products, `2,000,423` distinct FTS
  terms including unique SKUs):
  - `.fts` on disk: `61.62 MiB`.
  - `fts_memory_kb` at open: `3,750 KiB` (`3.66 MiB`, down from >380 MiB eager v2 heap).
  - Total process RSS: `81.1 MiB` after open, `92.2 MiB` after FTS/SKU/typo/admin queries (well
    within Cloud Run's 512 MiB limit).
  - Live query latencies at 1M rows: exact SKU suggest `4.2 ms` / search `5.8 ms`, `oled` suggest
    `15.0 ms` / search `27.6 ms`, edit-distance-1 typo `ultrabok` on 2M terms `11.0 ms` / `26.5 ms`.
- Unit test `lazy_disk_fts_opens_without_reading_blocks_handles_high_cardinality_skus_and_delta_merges`
  verifies lazy open bytes, inline singleton SKU lookup, large-vocab typo fallback, live mutations,
  and streaming base+delta merge; `rizzdb-index` loom suite passes with `--cfg loom -D warnings`.

