---
id: ISS-0166
title: "Parallelize cold batched preads and fix chunk coalescing and double cache misses in rizzdb-lsm"
status: done
priority: P1
depends: []
adrs: [ADR-0011]
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0166 — Parallelize cold batched preads and fix chunk coalescing and double cache misses in rizzdb-lsm

## Goal

On cold cache over a latency-bound disk or Cloud Run / gVisor filesystem where `posix_fadvise(WILLNEED)` is ignored, a 10-key random primary-key lookup (`SELECT id, sku, name, category_id, brand, price_cents, stock FROM products WHERE id IN (...)`) on column-primary `products` takes `166.1 ms` (`158.9 ms` in `file_read`, `72` serial `file_reads` at ~`2.2 ms` each, `134` reported `block_cache_misses`):
1. In a column-major clustered run, the 7 column chunks of one row group lie far apart on disk (`> COALESCE_SPAN`), so `RunHandle::chunks` falls back to serial one-by-one `pread`s across all 7 chunks × ~9–10 touched groups, and `RunHandle::get_sorted` / `get_sorted_entries_columns` also read key-tree / row-tree blocks serially.
2. `RunHandle::chunks` checks the block cache (`cache.get_chunk`) and then falls back to `chunk_as`, which probes `cache.get_chunk` a second time for the exact same uncached chunk — double-counting `block_cache_misses` (`134` misses for ~72 reads) and doubling cache lock traffic.
3. `RunHandle::chunks` uses all-or-nothing span coalescing: if one missed column lies far away, adjacent missed columns in the same group are not coalesced either.

When this issue closes:
- `VfsReadFile` gains `supports_parallel_reads(&self) -> bool` (default `false`; `true` on OS `StdFile`, forwarded by `ReadAheadFile` and `CheckedReadFile`) and `read_many(&self, ranges: &[(u64, usize)]) -> Result<Vec<Vec<u8>>>` (default sequential loop for `SimVfs`/deterministic VFS; backed by a lazy bounded 16-worker lock-free `pread` pool on `StdFile`, keeping `rizzdb-lsm` 100% thread-free per `ADR-0011`, with a dated amendment on `ADR-0011`).
- `RunHandle::chunks` eliminates double cache-miss probes, greedily coalesces any contiguous subset of missed chunks within `COALESCE_SPAN`, and reads multiple uncached spans via `RunHandle::file_read_many` (recording exact wall-clock `Phase::FileRead` and exact `Counter::FileReads` / `Counter::FileReadBytes` on the caller thread).
- When `supports_parallel_reads()` is true, `multi_point_read_columns` prefetches uncached `(group, chunk)` spans across all touched groups per run via `RunHandle::prefetch_group_chunks` + `file_read_many` (avoiding duplicate `will_need` I/O), and `RunHandle::get_sorted` / `get_sorted_entries_columns` prefetch multiple uncached entry blocks via `RunHandle::prefetch_entry_blocks` + `file_read_many`.
- Tests verify: (a) `StdFile::read_many` correctness, EOF truncation, and concurrency on real OS files, (b) no double-counted `block_cache_misses` in `RunHandle::chunks`, (c) greedy subset coalescing reduces `file_reads` when some chunks are adjacent and another is far, (d) parallel cold-read fan-out on a latency-injected `VfsReadFile` with `supports_parallel_reads() == true` returns identical results, surfaces `Io` / corruption errors, reports exact `FileReads`/`FileReadBytes` counters, and achieves multi-fold wall-clock speedup on batched key + column lookups.

## Outcome

- Extended [`VfsReadFile`](../../crates/rizzdb-log/src/vfs.rs) with `supports_parallel_reads(&self) -> bool` (default `false`; `true` on Unix `StdFile`) and `read_many(&self, ranges: &[(u64, usize)]) -> Result<Vec<Vec<u8>>>` (default sequential loop for `SimVfs` and deterministic VFSs). Wrapped `StdFile`'s descriptor in `Arc<File>` and backed multi-range `read_many` calls with a lazy, bounded 16-worker OS `pread` pool (`ReadPool`) where the calling thread participates in batch work (deadlock-free, single `fstat` per batch, prompt queue cleanup so file descriptors are never retained). Forwarded both methods in `ReadAheadFile` (`crates/rizzdb-demo-shop/src/readahead.rs`) and `CheckedReadFile` (`crates/rizzdb-txn/src/checked_vfs.rs`). Added dated amendment `### 2026-12-07, ISS-0166` to `ADR-0011`.
- Added `RunHandle::supports_parallel_reads` and `RunHandle::file_read_many` in `crates/rizzdb-lsm/src/run/handle.rs`, recording exact wall-clock `Phase::FileRead` and `Counter::FileReads` / `Counter::FileReadBytes` on the calling thread while keeping `rizzdb-lsm` thread-free and `loom`-clean.
- Rewrote `RunHandle::chunks` in `crates/rizzdb-lsm/src/run/fetch.rs` to probe the block cache once per chunk (eliminating the double-counted `block_cache_misses` bug), greedily coalesce contiguous subsets of missed chunks within `COALESCE_SPAN` and `4 * needed + 4096` (`coalesce_chunk_ranges`), and dispatch coalesced spans via `file_read_many`.
- Added `RunHandle::prefetch_group_chunks` (used in bounded 16-group waves by `multi_point_read_columns` in `crates/rizzdb-lsm/src/iter.rs` when `supports_parallel_reads()` is true, skipping redundant `will_need` hints) and `RunHandle::prefetch_entry_blocks` / `for_each_entry_block` (used in bounded 32-block waves by `RunHandle::get_sorted` and `RunHandle::get_sorted_entries_columns`).
- Lowered `HISTORY_REFS` ratchet in `tools/xtask/src/refs.rs` from `3361` to `3359`.
- Verification: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` (default & `--all-features`), `scripts/records.py check`, `scripts/check-bench-plain.py` (13/13), 45/45 `loom` tests, workspace doctests, 133/133 release `differentials`, and `cargo nextest run --workspace --profile ci` (1494/1495 on first run + 3/3 `process_kill` passing in 4.3s with the same seed `2454167516836694479`, flake logged in `docs/suggestions.md`). New tests: `std_file_read_many_reads_ranges_truncates_eof_and_handles_concurrency`, `chunks_counts_each_miss_once_and_coalesces_adjacent_subsets`, and `parallel_read_many_speeds_up_batched_cold_lookups_and_propagates_errors` (column-primary and row-primary).

