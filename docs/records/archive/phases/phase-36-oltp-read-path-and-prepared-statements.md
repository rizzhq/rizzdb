# Phase 36 — Embedded OLTP read path, O(1) block cache, and prepared statements

- **Status:** Closed (2026-11-30; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), `Q4` ("Read path & point-read tuning") + `N1` follow-up (prepared statements)

## Goal

Close the single-threaded embedded OLTP read gap against SQLite 3.45.1 measured on the devbox
(`accounts(id BIGINT PRIMARY KEY, balance BIGINT NOT NULL, filler TEXT NOT NULL)`, 100k rows):

- **Baseline (devbox, release, 1 thread):**
  - Mixed OLTP 50/40/10 (`Sync` vs `FULL`): RizzDB **802 tx/s** vs SQLite **417 tx/s** (**1.92× faster** — commit/WAL path is already ahead).
  - Mixed OLTP 50/40/10 (`Async` vs `NORMAL`): RizzDB **51 009 tx/s** vs SQLite **34 995 tx/s** (**1.46× faster**).
  - Point read (1 txn, Txn API vs prepared SQLite): RizzDB **94k ops/s (9.2 µs)** vs SQLite **1 041k ops/s (0.9 µs)** (11× slower).
  - Point read (ad-hoc SQL): RizzDB **47k ops/s (18.8 µs)** vs SQLite **127k ops/s (6.9 µs)** (2.7× slower).
  - Range scan 100 rows: RizzDB **2.46k ops/s (205 µs)** vs SQLite **46.9k ops/s (19.6 µs)** (19× slower).

No on-disk format or durability protocol changes.

## Design & work items

1. **O(1) `BlockCache` LRU (`crates/rizzdb-lsm/src/cache.rs`):** inspired by `refs/sqlite/src/pcache1.c` and `refs/rocksdb/cache/lru_cache.cc`, replace the per-shard `BTreeMap<u64, Key>` + `SipHash` `HashMap` + `concat()` shard hashing with an index-based intrusive doubly-linked list (`Vec<Option<Node>>`, 100% safe Rust) and a fast non-cryptographic hasher for `(FileId, u64, u16)`. Every cache hit is O(1) with zero heap allocation.
2. **Low-allocation point reads (`crates/rizzdb-lsm/src/keylog.rs`, `crates/rizzdb-txn/src/lsm/read.rs`, `crates/rizzdb-txn/src/txn.rs`):**
   - Stack-allocated memtable slices in `LsmAuthority::owner_in` and `row_in` when `frozen` is empty.
   - Short-circuit `KeyLogRoot::newest_at` on the newest visible PUT (reverse run scan).
   - Fast-path empty write-set in `Txn::get_by_pk_unguarded` (single catalog lookup, skip `writes` BTreeMap).
3. **Bounded, zero-clone, zero-resort `scan_range` (`crates/rizzdb-lsm/src/keylog.rs`, `iter.rs`, `crates/rizzdb-txn/src/lsm/read.rs`, `txn.rs`):**
   - `KeyLogRoot::cursor_bounded` + `MergeCursor::with_bounds` prune unsealed key-log tail entries and L0 runs outside `[from, upper]` before cloning/sorting.
   - Eliminate per-row `kv.key.clone()` and `rows[i].clone()` in `LsmAuthority::key_chunk`, with a direct path when `RowId`s ascend.
   - Skip redundant `overlay` and `rows.sort_by(...)` in `Txn::scan_range_unguarded` when the transaction has no buffered writes to the table.
4. **Prepared statements & O(1) PK SQL fast-paths (`crates/rizzdb-query/src/sql/`, `crates/rizzdb/src/lib.rs`):**
   - Positional `$1, $2, ...` parameters in lexer, parser (`SqlArg`, `SqlExpr::Param`), and `PreparedSql` / `prepare_sql`.
   - Direct `get_by_pk` fast-paths for single-column PK `SELECT`, `UPDATE`, and `DELETE` (turning SQL `UPDATE`/`DELETE` by PK from O(N) table scans into O(1) lookups).
   - Public facade `Database::prepare`, `Connection::prepare`, `PreparedStatement`, `Connection::execute_prepared`, and `Connection::query_prepared`.

## Exit criteria

1. All 4 work items implemented with unit and integration tests (no `unsafe`, no new dependencies).
2. Measurable speedup on the devbox SQLite comparison benchmark across point read (Txn API & prepared SQL) and 100-row range scan, recorded in `## Outcome`.
3. All workspace checks pass (`fmt`, both `clippy` commands, `cargo xtask check-disallowed`, `doc`, `doctest`, `nextest` for `rizzdb-lsm`, `rizzdb-query`, `rizzdb`, and `scripts/check-bench-plain.py`).

## Outcome

All exit criteria met (**local checks only**):

- **Devbox benchmark before vs. after (100k rows, 1 thread, release):**
  - Prepared SQL point read (`SELECT balance FROM accounts WHERE id = $1`): **88.7k ops/s (p50 9.6 µs)** vs ad-hoc SQL **43.5k ops/s (p50 19.2 µs)** — **2.0× speedup**, within 0.3 µs of raw `Txn::get_by_pk` (9.3 µs).
  - Raw `Txn::get_by_pk` (1 txn): Row-LSM **94.3k → 104.9k ops/s** (p50 9.2 → 8.0 µs, **+11%**); Column-primary **93.5k → 104.5k ops/s** (p50 9.5 → 7.6 µs, **+12%**).
  - 100-row `scan_range`: Row-LSM **2 458 → 2 830 ops/s** (p50 204.6 → 156.2 µs, **-24% p50**); Column-primary **2 397 → 2 656 ops/s** (p50 247.8 → 195.8 µs, **-21% p50**).
  - Mixed OLTP 50/40/10 (`Async` vs SQLite `NORMAL`): Row-LSM **51.0k → 57.4k ops/s** (**1.64× faster than SQLite**); Column-primary **49.8k → 58.3k ops/s** (**1.67× faster than SQLite**). Mixed OLTP `Sync` stays **1.8–1.9× faster than SQLite `FULL`**.
- **Architectural takeaway:** the remaining read-only gap to SQLite (8 µs vs 0.9 µs point read; 156 µs vs 19.6 µs 100-row range scan) is structural to the two-tree LSM indirection (`key_tree` `PK → RowId` followed by `row_tree` `RowId → Row`) plus full-row `Vec<Value>` decoding on `get_by_pk`. Closing that next order-of-magnitude gap requires projected/direct-to-value PK reads and/or an inline PK-clustered storage or row cache (left in `Q4` *Remaining*).
- **Verified locally:** `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, `cargo test --doc --workspace`, `cargo nextest run -p rizzdb-lsm -p rizzdb-query -p rizzdb --profile ci` (239/239 passed), `RIZZDB_STORAGE=column cargo nextest run -p rizzdb --profile ci` (3/3 passed), and `scripts/check-bench-plain.py` (11/11 ok).
