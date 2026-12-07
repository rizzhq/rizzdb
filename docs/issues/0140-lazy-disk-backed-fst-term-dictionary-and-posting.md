---
id: ISS-0140
title: "Lazy disk-backed FST term dictionary and posting blocks for sub-5ms FTS open"
status: planned
priority: P1
milestone: MS-0015
depends: []
created: 2026-12-07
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
