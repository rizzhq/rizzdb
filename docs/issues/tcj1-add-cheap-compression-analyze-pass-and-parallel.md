---
id: ISS-tcj1
title: "Add cheap compression Analyze pass and parallel bulk encoding and index builds"
status: done
priority: P1
depends: []
created: 2026-12-08
closed: 2026-12-08
adrs: [ADR-0051, ADR-0034]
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

## Outcome

Implemented both the DuckDB-style compression `Analyze` pass and ADR-0011-compliant bounded parallelism across bulk column loading, FTS/JSON-bitmap builds, and multi-index waits without altering any on-disk format or compression ratio:

1. **Zero-allocation `Zone::of_column` & compression `Analyze` pass (`crates/rizzdb-lsm`):**
   - Added [`Zone::of_column`](crates/rizzdb-lsm/src/colblock.rs) and switched [`GroupBuilder::finish`](crates/rizzdb-lsm/src/group.rs) from materializing `Vec<Value>` to computing column zone maps directly from typed `ColumnVec` buffers.
   - Added [`choose_best_encoding`](crates/rizzdb-lsm/src/encoding.rs) computing exact encoded byte lengths (and strict FSST lower bounds) before allocating or encoding candidate buffers so losing codecs (`Plain`, `For`, `Rle`, `Dict`, `DictFsst`, `Fsst`) are never materialized and unique text columns skip dictionary code packing, while matching `candidates()` identically (`writer_chooses_the_smallest_encoding` oracle verified).
2. **ADR-0011-compliant bounded parallelism via `Executor` (`crates/rizzdb-txn`, `crates/rizzdb-index`, `crates/rizzdb-lsm`):**
   - Added `Executor::concurrent_workers(&self) -> usize` (implemented on [`WorkerPool`](crates/rizzdb-txn/src/executor/pool.rs), returning `0` on deterministic `SeededExecutor`, under `loom`, and from worker threads) and a work-stealing [`run_parallel`](crates/rizzdb-txn/src/executor.rs) helper so callers never stall behind busy background tasks.
   - Added [`SortedFtsShard`](crates/rizzdb-index/src/fts.rs), `FtsBulkBuilder::into_sorted_shard`, and K-way streaming v3 merge `FtsBulkBuilder::write_merged_with_ts` (byte-identical to single-shard `FtsBulkBuilder` and `FtsIndex` across 2- and 4-shard tests) and wired sharded parallel builds into [`EngineInner::build_fts_shards_from_table`](crates/rizzdb-txn/src/fts.rs).
   - Added [`JsonBitmapIndex::merge_disjoint`](crates/rizzdb-index/src/json_bitmap.rs) (byte-identical to single build) and wired sharded parallel builds into [`EngineInner::build_json_bitmap_from_table`](crates/rizzdb-txn/src/json_bitmap.rs).
   - Added [`RunWriter::push_encoded_group`](crates/rizzdb-lsm/src/run/writer.rs) (byte-identical to `RunWriter::push_value`) and pipelined caller+worker `GroupBuilder::finish` encoding in [`LsmAuthority::bulk_load_write`](crates/rizzdb-txn/src/lsm/durable.rs).
   - Enabled caller-assisted stepping in [`EngineInner::wait_index_ready`](crates/rizzdb-txn/src/build.rs) when backed by a concurrent `WorkerPool` (stopping the background build handle cleanly upon `Step::Done`), saturating caller + worker cores during multi-index builds.

### Measurements (`rizzdb-demo-shop --scale 1m --seed-only`, `--release`, 2-vCPU VM)

- Wall time: `40.68 s` (`ISS-e696`) → **`31.64 s`** (`-22.2%`, **7.7× faster** than baseline `244.04 s`, **1.51× faster** than SQLite's `47.69 s`), with CPU utilization rising from `1.07×` to `1.57×` on 2 vCPU (`33.34 s` on confirmation run alongside concurrent `cargo doc`).
- Peak RSS: `286.2 MiB` → **`282.5 MiB`** (`2.9×` lower than baseline `812.0 MiB`).
- Disk size: **`213.6 MiB`** (identical compression ratio; `3.4×` smaller than SQLite's `734 MiB`).

### Verification

- `cargo fmt --all --check`, `cargo clippy --workspace` (`--all-targets`, `--lib --bins`, `--release`, `-D warnings`), `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` (default & `--all-features`), `cargo test --doc --workspace`, `scripts/check-bench-plain.py` (13/13), per-crate `cargo check` (6/6), `scripts/records.py check`.
- `cargo nextest run --workspace --profile ci`: 1535/1535 passed.
- `loom` concurrency suite (`rizzdb-index`, `rizzdb-lsm`, `rizzdb-txn`): 45/45 passed.
- Release differentials (`--release --profile differentials`): 133/133 passed.
- `RIZZDB_LSM_TINY=1` (`rizzdb-lsm`/`rizzdb-index` 203/203, `rizzdb::bulk_load` 4/4) and `RIZZDB_STORAGE=column` (`rizzdb::bulk_load` 4/4, `rizzdb-txn` 43/43): all passed.


