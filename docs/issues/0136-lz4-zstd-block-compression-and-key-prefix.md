---
id: ISS-0136
title: "LZ4/Zstd block compression and key prefix compression for row and index runs"
status: planned
priority: P1
milestone: MS-0014
depends: []
created: 2026-12-07
---

# ISS-0136 — LZ4/Zstd block compression and key prefix compression for row and index runs

## Goal

- Row-primary, key-tree, and ordered-index `.run` files (`crates/rizzdb-lsm/src/run.rs`) store
  uncompressed blocks with no key prefix compression and duplicate `RowId.sequence` in ordered
  index entries. Measured disk footprint gaps: OLTP standing table `511–579 MiB` non-WAL vs
  PostgreSQL `272 MiB` and SQLite `125 MiB` (2–4×); Probe B `36.7 MiB` row vs MySQL InnoDB
  `16.1 MiB` and SQLite `9.4 MiB`; Probe C `381.7 MiB` with `5.05×` zlib-1 headroom (`75.2 MiB`).
- Reference: `refs/rocksdb/table/block_based/block_builder.cc` (restart-point key prefix
  compression + LZ4/Zstd blocks), `refs/leveldb/doc/table_format.md`,
  `refs/victoriametrics/lib/mergeset/encoding.go`.
- When closed: row/key/index run blocks support key prefix compression (restart points) and
  configurable fast block compression (LZ4 or Zstd), cutting row-primary and index on-disk size
  by ≥ 2.5× while keeping warm point-read latency within 5 % of baseline.
