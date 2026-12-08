---
id: ISS-tcj1
title: "Add cheap compression Analyze pass and parallel bulk encoding and index builds"
status: planned
priority: P1
depends: []
created: 2026-12-08
---

# ISS-tcj1 — Add cheap compression Analyze pass and parallel bulk encoding and index builds

## Goal

Comparing RizzDB against DuckDB (`refs/duckdb/src/storage/table/column_data_checkpointer.cpp` and `optimistic_data_writer.cpp`) reveals two remaining engine-wide throughput bottlenecks during bulk ingestion, compaction, and index builds:

1. **Trial-encoding losing compression codecs (`crates/rizzdb-lsm/src/encoding.rs`):** For every column chunk (and every shredded JSON subcolumn), RizzDB allocates and fully encodes multiple candidate buffers (`Plain`, `For`, `Delta`, `Rle`, `Dict`, `DictFsst`, `Fsst`, `Lz4`) and discards all losers. DuckDB instead runs a lightweight zero-allocation `Analyze()` estimator and only encodes the winning codec.
2. **Single-threaded bulk encoding and synchronous secondary index builds:** `bulk_load_write`, `compact_table`, `build_json_bitmap_from_table`, and `build_and_persist_fts_from_table` execute strictly on one thread (`USER/WALL ≈ 1.1x` on 2 vCPU, leaving 75 %+ of CPU idle on 4+ vCPU machines).

When this issue closes:
- `crates/rizzdb-lsm/src/encoding.rs` uses cheap size estimation (`Analyze` pass) for deterministic codecs (`Plain`, `For`, `Delta`, `Rle`, `Dict`) before allocating/encoding buffers so losing candidates are never materialized, preserving identical on-disk chunk formats and compression ratios.
- Bulk run encoding (and/or row-group column encoding) and FTS/JSON-bitmap bulk builds leverage bounded parallelism via the engine's thread management (respecting ADR-0011 and deterministic on-disk output).
- All tests, differentials, loom tests, and compression ratio invariants pass, bringing bulk table ingestion + index build close to multi-core hardware throughput.

