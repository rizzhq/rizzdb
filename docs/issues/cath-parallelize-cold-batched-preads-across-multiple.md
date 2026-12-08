---
id: ISS-cath
title: "Parallelize cold batched preads across multiple runs and report RowPoints rows_fetched"
status: done
priority: P1
depends: []
adrs: [ADR-0011]
created: 2026-12-08
closed: 2026-12-08
---

# ISS-cath — Parallelize cold batched preads across multiple runs and report RowPoints rows_fetched

## Goal

Even after `ISS-0166` added single-file `VfsReadFile::read_many`, a cold 10-key random primary-key lookup (`SELECT id, sku, name, category_id, brand, price_cents, stock FROM products WHERE id IN (...)`) on a 1M-row column-primary table still takes `99.2 ms` (`94.1 ms` in `file_read`, `74` `file_reads`, `80` `block_cache_misses`) on latency-bound storage (Cloud Run / gVisor):
1. With default `run_target_bytes = 8 MiB`, 10 random keys span ~8–10 separate runs in both the key tree and the row tree.
2. `Levels::get_sorted` and `Levels::get_sorted_entries_columns` iterate over touched runs one by one serially (so when each run holds 1 key, `blocks.len() == 1` and `read_many` is never used).
3. `multi_point_read_columns` loops `for (run, items) in per_run { run.prefetch_group_chunks(&items)?; }` serially across runs, waiting for each run's wave to finish before starting the next run.
4. `Scan::RowPoints` (`exec.rs`) does not update the thread-local `FETCHED` counter, so telemetry reports `rows_fetched = 0` when `rows_out = 10`.

When this issue closes:
- `Vfs` / `VfsReadFile` supports cross-file batched parallel reads (`read_many_files` via the existing bounded `ReadPool` on `StdVfs`, keeping `rizzdb-lsm` 100% thread-free per `ADR-0011`, with a dated amendment on `ADR-0011`).
- `multi_point_read_columns` prefetches uncached `(run, group, chunk)` spans across all touched runs in one bounded cross-file batch wave instead of serially per run.
- `Levels::get_sorted` and `Levels::get_sorted_entries_columns` prefetch uncached entry blocks across all touched runs of a level in one bounded cross-file batch wave before decoding.
- `Scan::RowPoints` reports exact `rows_fetched` (`batch.row_ids.len()`).
- Tests verify cross-file parallel speedup on a latency-injected VFS spanning multiple runs (both key-tree and column-primary row-tree), exact `FileReads`/`FileReadBytes` counters, error/corruption propagation, and `RowPoints` `rows_fetched`.

## Outcome

- Extended [`VfsReadFile`](../../crates/rizzdb-log/src/vfs.rs) with `read_many_files(&self, requests: &[(Arc<dyn VfsReadFile>, u64, usize)]) -> Result<Vec<Vec<u8>>>` (default sequential loop over `file.read_at`). Generalized `ReadBatch`/`ReadPool` on Unix `StdFile` to execute multi-file batches concurrently on the existing 16-worker OS `pread` pool (keeping `rizzdb-lsm` thread-free and `loom`-clean per `ADR-0011`, with dated amendment `### 2026-12-08, ISS-cath`). Forwarded `read_many_files` in `ReadAheadFile` (`crates/rizzdb-demo-shop/src/readahead.rs`) and `CheckedReadFile` (`crates/rizzdb-txn/src/checked_vfs.rs`).
- Changed `RunFile::Own` to `Arc<dyn VfsReadFile>` and added `RunHandle::read_file` and `RunHandle::file_read_many_files` (`crates/rizzdb-lsm/src/run/handle.rs`), recording exact wall-clock `Phase::FileRead` and `Counter::FileReads`/`Counter::FileReadBytes` on the caller thread.
- Added `RunHandle::prefetch_runs_group_chunks` (`crates/rizzdb-lsm/src/run/fetch.rs`) and wired it into `multi_point_read_columns` (`crates/rizzdb-lsm/src/iter.rs`) so uncached `(run, group, chunk)` spans across multiple touched runs execute in one cross-file parallel wave.
- Added `RunHandle::get_sorted_multi_run` and `RunHandle::get_sorted_entries_columns_multi_run` (`crates/rizzdb-lsm/src/run/fetch.rs`) and wired them into `Levels::get_sorted` / `Levels::get_sorted_entries_columns` (`crates/rizzdb-lsm/src/version.rs`) so deeper-level disjoint runs prefetch uncached entry blocks in bounded cross-file waves of `PARALLEL_BLOCK_WINDOW`.
- Updated `Scan::RowPoint` and `Scan::RowPoints` (`crates/rizzdb-query/src/exec.rs`) to record exact `rows_fetched` (`FETCHED`).
- Verification: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo clippy --workspace --all-targets --release -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` (default & `--all-features`), 45/45 `loom` tests, 1520/1520 `ci` nextest, workspace doctests, 13/13 `scripts/check-bench-plain.py`, 132/133 release `differentials` + `deep_trees_read_equal_the_model_and_settle` passing on re-run (random depth threshold flake logged in `docs/suggestions.md`), and per-crate checks. New/extended tests: `std_file_read_many_files_reads_across_multiple_files_concurrently`, `parallel_read_many_speeds_up_batched_cold_lookups_and_propagates_errors` (single-run + multi-run `4 KiB` target across `Column` and `Lsm`), and `row_point_and_row_points_report_rows_fetched`.


