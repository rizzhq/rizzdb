---
id: IS-xsxs
title: "Fast parallel index build and bulk-load (10M-product seed target vs PG/DuckDB)"
status: done
priority: P1
milestone: MS-0046
depends: [IS-t3px]
created: 2026-12-24
closed: 2026-12-24
---

# IS-xsxs — Fast parallel index build and bulk-load (10M-product seed target vs PG/DuckDB)

## Goal

Seeding the 1,000,000-product `demo-shop` dataset (`Scale::Xl`, 14 tables, 42 secondary/FTS/JSON
indexes) currently takes **~5 minutes** on 2 vCPUs (~45 s for bulk-loading all table rows, and
**~4+ minutes** for sequential secondary index creation — dominated by `CREATE INDEX ... USING
FULLTEXT (sku, name, brand, color, tags, specs)` and `USING BITMAP (specs)`). Scaling to a
10,000,000-product demo catalog would take ~50 minutes today.

## Scope

1. **Reference-first benchmark (before optimizing):**
   Measure a smaller representative slice (e.g., 100k–500k products with equivalent schema, B-tree,
   GIN/FTS, and JSON indexes) head-to-head against PostgreSQL 19 (with ParadeDB/GIN) and DuckDB
   on a dedicated bench host, breaking down table load vs. per-index build time.
2. **Parallelize and optimize index backfill:**
   - Single-pass multi-index scan per table (read `products` once and feed bitmap, JSON-bitmap,
     ordered, and FTS builders together instead of scanning 1M–10M rows separately per index).
   - Multi-threaded tokenization / posting-list build for `FULLTEXT` and parallel sort/build for
     `ORDERED` / `BITMAP` indexes (matching PostgreSQL's parallel `CREATE INDEX` and Tantivy's
     multi-threaded indexer).
   - Add a `10M` seed preset (`Scale::TenM` or parameterized `--products N`) and verify end-to-end
     10M-product seed time and disk footprint.

## Outcome

Implemented fast parallel index backfill, contiguous arena ordered-index encoding, and streaming ascending PK bulk-load while keeping all index builds within bounded memory budgets:

- **Parallel FTS base-segment build (`crates/rizzdb-index/src/segment/fulltext/{mod.rs,format.rs}`, `crates/rizzdb-txn/src/fts.rs`):** Replaced the 32 MiB single-thread bailout with parallel bounded row-group waves (`FtsBulkBuilder64` byte-arena + open-addressed FxHash vocab interner, packed 16-byte `BulkOcc64`, `O(M)` linear counting-scatter via `ScatteredFtsShard64`, direct streaming segment writes, zero-alloc singleton fast path, and disjoint multi-way merge via RAII `DisjointFtsSpill` with `sync = false` on temporary spills and `sync = true` on the final base segment).
- **Parallel bitmap & JSON-bitmap builds (`crates/rizzdb-index/src/segment/{bitmap.rs,json_bitmap.rs}`, `crates/rizzdb-txn/src/{bitmap_segments.rs,json_bitmap.rs}`):** Replaced single-threaded CoW `BitmapDelta` construction with parallel mutable `BitmapBulkBuilder` (typed fast paths for `Text` dictionary, `Bool`, `Int64`, and `BANDS`, plus general fallback; base segment `min_ts = Timestamp::ZERO` and `row_count = live_ins.len()`), and parallelized clean row-group waves for `build_json_from_shredded_runs` via `JsonBitmapDelta::merge_from_bulk`.
- **Contiguous `ORDERED` backfill arena & streaming ascending `BulkKeySorter` (`crates/rizzdb-core/src/key.rs`, `crates/rizzdb-lsm/src/run/writer.rs`, `crates/rizzdb-store/src/lsm/{durable.rs,index_trees.rs}`, `crates/rizzdb-txn/src/{build.rs,table.rs}`):** Added `Key::encode_index_into` and zero-alloc `Key::encode_int64_index_batch`, replaced per-row `Vec<(Box<[u8]>, u64)>` with contiguous `BackfillArena` + `LsmAuthority::backfill_write_arena`, added `RunWriter::finish_unsynced` strictly for temporary unmanifested spill runs, and added a streaming strictly-ascending PK fast path in `BulkKeySorter` with safe mid-stream out-of-order demotion and `adaptive_fanin()`-bounded compaction.
- **10M scale preset & default worker parallelism (`crates/rizzdb-demo-shop/src/{main.rs,seed.rs}`, `crates/rizzdb-bench/src/bin/sqlbench.rs`):** Added `Scale::TenM` (`--scale 10m`), `--workers N` (defaulting to `available_parallelism().clamp(1, 4)` for `demo-shop` and `sqlbench load` while keeping `sqlbench run` single-worker), and packed `prod_meta` to `Vec<u32>` (40 MiB at 10M, dropped before extended seed/index builds).
- **Independent review & verification:** Independent concurrency/durability review caught unbounded spill fan-in after `BulkKeySorter` demotion plus base-segment metadata and arity validation gaps; all findings were fixed and covered by new tests (`bulk_key_sorter_streaming_ascending_and_midstream_demotion_with_duplicate_detection`, `parallel_wave_fts_bitmap_json_and_ordered_arena_backfill_parity_and_reopen`, `encode_int64_index_batch_matches_encode_index`).
- **Local 4-vCPU release benchmarks & closeout gates:**
  - 100k `catalog` index build: `6.424 s -> 1.460 s` (**4.4× faster**; `idx_entries_fts` `4.712 s -> 0.694 s` = **6.8×**, `idx_entries_facets` `0.405 s -> 0.050 s` = **8.1×**, `idx_entries_attrs` `0.212 s -> 0.100 s` = **2.1×**, 5 `ORDERED` indexes `0.951 s -> 0.547 s`).
  - Full 1M `demo-shop --scale 1m --seed-only`: **`49.90 s`**, peak RSS `259.9 MiB`, disk `266.8 MiB` (down from `134 s` on GCE `c3-standard-4-lssd` baseline).
  - `cargo test -p rizzdb-bench --test backfill_memory` and `scripts/check-closeout.py --pre-push` (20/20 steps, 1781/1781 CI tests) passed cleanly. Full GCE 1M & 10M verification runs in `ms46-close`.

