# Phase 38 — MVCC-safe sharded primary-key row cache

- **Status:** Closed (2026-11-30; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), `Q4` ("Read path & point-read tuning")

## Goal

Eliminate the structural two-tree LSM indirection (`key_tree` `PK → RowId` followed by `row_tree`
`RowId → Row`) on warm OLTP primary-key point reads (`get_by_key` and `get_by_key_projected`)
without changing the on-disk format, crash recovery, or MVCC snapshot isolation.

## Concurrency & MVCC correctness design

Each `LsmAuthority` owns a bounded, 16-shard O(1) intrusive-LRU `RowCache` (`row_cache_bytes` in
`LsmConfig`, disabled when `0` or when `block_cache_enabled() == false` in `CheckedVfs` tests)
and a `write_gen: AtomicU64` generation counter:

1. **Cached entry invariant:** each entry stores `(key: Box<[u8]>, valid_from: Timestamp, row_id: RowId, row: Row)` representing the latest committed live version of `key` as of `valid_from`.
2. **Reads (`get_by_key`, `get_by_key_projected`):**
   - **Fast path:** `row_cache.get(key, read_ts)` returns a hit **only if `read_ts >= entry.valid_from`**. Because `Row` wraps `Arc<[Value]>`, a hit performs 1 shard lookup + 1 `Arc::clone` with zero LSM lookups, zero block decoding, and zero heap allocations. Historical snapshots (`read_ts < valid_from`) automatically miss and read full MVCC history from LSM.
   - **Miss path:** captures `wgen = write_gen.load(Acquire)` before loading `LsmRoot`. Only if `(wgen & 1) == 0`, `read_ts >= applied`, and `write_gen` is still `wgen` under the cache shard lock (`insert_if_clean`) does the miss populate the cache. Negative (`None`) lookups are never cached, preserving Bloom-filter behavior.
3. **Writes (`LsmAuthority::apply`, single-writer under `LockClass::Authority`, before `visible_ts` advances):**
   - Increments `write_gen` (odd) before updating storage/cache, updates/evicts any **already-cached** keys via `update_if_present(key, commit_ts, Some((rid, row)) | None)` (no cold bulk-load insertion overhead), publishes the new `LsmRoot` and `applied`, then increments `write_gen` (even).
   - Because `visible_ts` advances only after `apply` returns, no reader can ever observe `read_ts >= commit_ts` while a stale entry remains in `RowCache`.
4. **DDL (`schema_changed`):** clears `RowCache` so dropped/added columns always conform cleanly.
5. **Locking (ADR 0019):** `RowCache` shards are untimed leaf mutexes never acquired in the commit section (`assert_outside_commit_section`) and never nesting any other lock.

## Exit criteria

1. `RowCache` implemented in `crates/rizzdb-txn/src/lsm/row_cache.rs` (zero `unsafe`, zero new dependencies) and wired into `LsmAuthority` (`get_by_key`, `get_by_key_projected`, `apply`, `schema_changed`).
2. Unit and MVCC integration tests verify: historical snapshot isolation across updates/deletes, cache invalidation on `DELETE` and DDL, capacity-bounded LRU eviction, and `row_cache_bytes = 0` disablement.
3. Major speedup on warm OLTP point reads (both `Txn::get_by_pk` and `PreparedStatement::query`) on both row-primary and column-primary tables, recorded in `## Outcome`.
4. All workspace checks pass (`fmt`, both `clippy` commands, `cargo xtask check-disallowed`, `doc`, `doctest`, `nextest` for `rizzdb-txn`, `rizzdb-query`, `rizzdb`, `RIZZDB_STORAGE=column`, and `scripts/check-bench-plain.py`).

## Outcome

All exit criteria met (**local checks only**):

- Implemented 16-shard O(1) intrusive-LRU `RowCache` with `splitmix64` avalanche hashing in `crates/rizzdb-txn/src/lsm/row_cache.rs`, wired into `LsmAuthority` (`get_by_key`, `get_by_key_projected`, `apply`, `schema_changed`) and configurable via `LsmConfig::row_cache_bytes` (32 MiB default, `0` in `tiny()` or when `block_cache` is disabled).
- Added unit test `mvcc_validity_invalidation_and_write_gen_guard` and end-to-end MVCC test `mvcc_row_cache_preserves_snapshot_isolation_across_updates_and_deletes`.
- **Devbox benchmark (100k rows, 1 thread, release — RizzDB vs. native C SQLite 3.45.1 WAL):**
  - **Prepared SQL point read (1 txn/op):** **303.0k ops/s (p50 2.2 µs)** Row-LSM / **304.0k ops/s (p50 2.2 µs)** Column vs SQLite **241.7k ops/s (p50 3.7 µs)** — **1.25× faster than SQLite** (6.4× faster than pre-Phase 36 ad-hoc SQL).
  - **Warm point read (1 txn):** **748.3k ops/s (p50 0.9 µs)** Row-LSM / **718.7k ops/s (p50 0.9 µs)** Column (`2b` p50 **0.7–0.8 µs**) vs SQLite **1 040.9k ops/s (p50 0.9 µs)** — **~8× speedup** over baseline (94k ops/s, 9.2 µs) and p50 parity with SQLite.
  - **Mixed OLTP 50/40/10 (`Async` vs SQLite `NORMAL`):** **97.0k ops/s (p50 3.4 µs)** Row-LSM / **92.1k ops/s** Column vs SQLite **35.0k ops/s (p50 12.1 µs)** — **2.77× faster than SQLite**.
  - **Mixed OLTP 50/40/10 (`Sync` vs SQLite `FULL`):** **749–823 ops/s** vs SQLite **417 ops/s** — **~1.9× faster than SQLite**.
- **Verified locally:** `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, `cargo test --doc --workspace`, `cargo nextest run -p rizzdb-txn --lib --profile ci` (190/190 passed), `cargo nextest run -p rizzdb-query -p rizzdb --profile ci` (97/97 passed), `RIZZDB_STORAGE=column cargo nextest run -p rizzdb --profile ci` (5/5 passed), and `scripts/check-bench-plain.py` (11/11 ok).
