# Phase 39 — Short range-scan fast path (`next_key_into`, intra-block hint, and scan-resistant `RowCache` lookup)

- **Status:** Closed (2026-12-01; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), `Q4` ("Read path & point-read tuning")

## Goal

Speed up short primary-key range scans (e.g. 100 rows: `WHERE id >= $1 AND id < $2`) on both cold
and warm working sets without changing the on-disk format or polluting `RowCache` with cold scans.

## Work items

1. **Zero-allocation `MergeCursor::next_key_into`, `MemCursor`, `KeyLogCursor`, and L1+ bound pruning (`crates/rizzdb-lsm/src/iter.rs`, `keylog.rs`):**
   - `MergeCursor::next_key_into` reuses a caller-supplied `Vec<u8>` buffer instead of allocating a `Box<[u8]>` per key walked in `key_chunk`.
   - `KeyLogCursor::next` avoids cloning `Arc<[u8]>` during min-source selection and takes a zero-allocation fast path when a key appears once across runs/tail (skipping `Vec`, `sort_resolved`, and `VecDeque`).
   - `MemCursor` stores row keys inline (`[u8; 8]`) and key-log keys as `Arc<[u8]>` directly (`MemKey`), eliminating per-entry `Box<[u8]>` heap allocations.
   - `MergeCursor::with_bounds` prunes empty cursors and L1+ levels against `[from, upper]` (using `Source::Run` directly when a single run overlaps), and `find_min` takes an O(1) single-source fast path.
2. **Sequential intra-block cursor hint in `RunHandle::get_sorted` (`crates/rizzdb-lsm/src/run/block.rs`, `fetch.rs`):**
   - Add `Block::search_from(start, before)` with an O(1) fast path when the next sorted key is at `start`.
   - Track `(block_idx, Arc<Block>, next_i)` across sorted keys in `get_sorted` to skip `index.search_from` and binary-search only the remaining suffix when consecutive keys fall in the same block.
3. **Zero-alloc memtable slices & scan-resistant `RowCache` lookup in `LsmAuthority::key_chunk` and `rows_in` (`crates/rizzdb-txn/src/lsm/read.rs`):**
   - Use stack slices instead of `Vec<Mem>` in `key_chunk` and `rows_in` when `root.frozen.is_empty()`.
   - Walk keys via `MergeCursor::next_key_into` (allocating key bytes only on resume/error).
   - When `RowCache` is non-empty, probe `row_cache.get(&key_buf, ts)` (scan-resistant: read-only, never inserts cold range-scan rows into `RowCache`) and only batch-fetch cache misses from `row_tree`.

## Exit criteria

1. All 3 work items implemented (zero `unsafe`, zero new dependencies) with unit and integration tests passing.
2. Measurable speedup on 100-row `scan_range` (both Row-primary LSM and Column-primary) on the devbox benchmark, recorded in `## Outcome`.
3. All workspace checks pass (`fmt`, both `clippy` commands, `cargo xtask check-disallowed`, `doc`, `doctest`, `nextest --workspace --profile ci`, `RIZZDB_STORAGE=column`, and `scripts/check-bench-plain.py`).

## Outcome

Measured on the devbox release OLTP benchmark (`100k` rows, 1 thread, `oltp-compare`, `10k` random 100-row `scan_range` calls):

| Workload | Baseline (pre-P36) | Phase 38 | **Phase 39** | Speedup vs. P38 / Baseline |
| --- | ---: | ---: | ---: | ---: |
| Row-primary LSM: 100-row `scan_range` | 2 458 ops/s (p50 204.6 µs) | 2 963 ops/s (p50 143.9 µs) | **9 411 ops/s (p50 94.8 µs)** | **3.18× / 3.83×** |
| Column-primary: 100-row `scan_range` | 2 397 ops/s (p50 247.8 µs) | 2 930 ops/s (p50 158.1 µs) | **9 477 ops/s (p50 94.4 µs)** | **3.23× / 3.95×** |

Point reads (`2d` prepared SQL ~280–285k ops/s, `2e` projected ~643–681k ops/s) and mixed OLTP (`4a` Sync ~841–906 ops/s, `4b` Async ~70–81k ops/s) remain intact with no regressions.

Remaining gap vs. SQLite B-tree (19.6 µs / 46.9k ops/s): per-op `Txn` setup (`sess.begin()`), multi-source LSM key merge, and 100 per-key `RowCache` shard lookups; closing this further (e.g. `Reader::scan_range` / batched cache lookup or sorted PK cache) is tracked under `Q4` in [docs/roadmap.md](../../roadmap.md).

**Verification (local checks only):**
- `cargo fmt --all --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo clippy --workspace --lib --bins -- -D warnings`
- `cargo xtask check-disallowed`
- `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`
- `cargo test --doc --workspace`
- `cargo nextest run --workspace --profile ci`
- `RIZZDB_STORAGE=column cargo nextest run -p rizzdb --profile ci`
- `scripts/check-bench-plain.py`

