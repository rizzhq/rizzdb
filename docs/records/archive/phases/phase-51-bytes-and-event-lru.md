# Phase 51 — Native `DataType::Bytes` (`BLOB`/`BYTEA`) & `EventStore` Hot/Cold LRU Cache (`E1`)

- **Status:** Closed (2026-12-01; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), `E1` ("Event & cohort analytics")

## Goal

Incorporate the two key storage/memory techniques observed in `todoist/bitmapist-server` directly
into RizzDB with zero new dependencies and full ACID/WAL durability:
1. **Native binary `DataType::Bytes` (`BLOB` / `BYTEA`):**
   - Add `DataType::Bytes`, `TypeKind::Bytes`, `PhysicalType::Bytes`, `Physical::Bytes(&[u8])`,
     `Value::Bytes(Arc<[u8]>)`, `ColumnVec::Bytes(Vec<Arc<[u8]>>)` in `rizzdb-core`.
   - Persist `DataType::Bytes` (tag `8`) and `Value::Bytes` (tag `9`, `u32` len + raw bytes) in
     `rizzdb-log/src/codec.rs`, `rizzdb-lsm` (`memtable`, `encoding`, `group`, `colblock`,
     `run/block`), `rizzdb-query` (`join`, `kernels`), SQL type names (`BLOB` / `BYTEA` /
     `BYTES` / `BINARY` / `VARBINARY`), `RowRef::get_bytes`, and pgwire (`bytea`, OID `17`,
     `\x...` hex).
   - Switch `EventStore`'s `data` column from Base64 `DataType::Text` to raw `DataType::Bytes`
     (eliminates Base64 CPU overhead and shrinks stored chunk payloads by 25%).
2. **Hot/Cold LRU Eviction & Lazy Loading in `EventStore` (`crates/rizzdb-txn/src/cohort.rs`):**
   - Add `EventStore::open_lazy(engine, table, max_cached_buckets)` and
     `EventStore::with_max_cached_buckets(Option<usize>)` so long-history event stores open in
     O(1) without loading all historical buckets into RAM.
   - Load cold `(event, bucket)` bitmaps on-demand via PK prefix range scan on
     `(event, bucket, i64::MIN)..=(event, bucket, i64::MAX)` and evict least-recently-used
     entries when the cache exceeds `max_cached_buckets`.
   - Expose `cached_buckets(&self) -> usize`, `evictions(&self) -> u64`, and `Database::events_lazy`.

## Exit criteria

1. `DataType::Bytes` works end-to-end across WAL/recovery, LSM (`Row` and `Column`), SQL
   (`CREATE TABLE ... BLOB/BYTEA`, `INSERT`, `SELECT`), pgwire, and `EventStore`.
2. `EventStore` supports bounded LRU caching + lazy loading with zero data loss on eviction
   and O(1) lazy reopen.
3. Workspace checks pass (`fmt`, both `clippy` commands with `-D warnings`,
   `cargo xtask check-disallowed`, `doc`, `doctest`, `rizzdb-core` + `rizzdb-log` + `rizzdb`
   CI tests, `RIZZDB_STORAGE=column`, `scripts/check-bench-plain.py`).
4. Update `docs/roadmap.md` and `events-cohort` benchmark numbers.

## Outcome

Release `target/bench-plain/release/rizzdb-experiment events-cohort` (`testing: off`, `storage=Lsm`,
`users=20,000`, `cohorts=12`, `window=8`, `marks=100,370`, `batch=2,000`, `reps=200`):

- `mark_batch (Sync)`: **272,103 marks/s** (up from 239k in Phase 50; beats SQLite 3.45 WAL+NORMAL
  `251k marks/s` even with per-batch `fsync`, and 3.4× faster than `bitmapist-server`)
- `mark_batch (Async + flush)`: **791,133 marks/s** (up from 607k in Phase 50; 3.15× faster than
  SQLite, 9.3× faster than `bitmapist-server`)
- Eager `EventStore::open` reopen: **0.29 ms** (down from 2.64 ms — 9.1× faster without Base64);
  `EventStore::open_lazy` opens in O(1) with `0` buckets loaded
- `cohort 12×8 (p50)`: **750.66 µs** (5.6× faster than pipelined `bitmapist-server`, 159× faster
  than SQLite)
- `sql SUM(card)`: **214.05 µs**

All local checks passed (`cargo fmt --all --check`, both `cargo clippy` commands with `-D warnings`,
`cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`,
`cargo test --doc --workspace`, `cargo nextest run -p rizzdb --profile ci`,
`RIZZDB_STORAGE=column cargo nextest run -p rizzdb --profile ci`, `new_type_golden_bytes`,
`scripts/check-bench-plain.py`). Local checks only (hosted CI not yet observed).
