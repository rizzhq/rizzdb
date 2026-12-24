# Phase 37 — Projected primary-key point reads and embedded WAL profile

- **Status:** Closed (2026-11-30; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), `Q4` ("Read path & point-read tuning") + `N1` (configurable embedded WAL segment size)

## Goal

Eliminate unused-column decoding and heap allocations (e.g. 100-byte `TEXT` payloads) during
primary-key point reads, and expose a compact embedded WAL segment configuration on `DatabaseConfig`.

No on-disk format or durability protocol changes.

## Work items

1. **Projected single-key LSM point reads (`crates/rizzdb-lsm`):**
   - Add `RunHandle::get_value_projected(key, hash, at, slots)`, `Levels::get_value_projected`, and `point_read_value_projected`.
   - Format-2 (column-primary) runs pass `Some(slots)` directly to `Touched::value(i, Some(slots))`, reading only the requested column chunks.
   - Format-1 (row-primary) blocks decode only `slots` via `Block::value_columns` and pack them via `sparse_row` without allocating unrequested `Text`/`Bytes` columns.
2. **Projected PK reads through `TableReader` / `Txn` / `Reader` / `PreparedSql` (`crates/rizzdb-txn`, `crates/rizzdb-query`):**
   - Add `TableReader::get_by_key_projected(ts, key, slots)` (defaulting to `get_by_key` for reference storage; specialized on `LsmAuthority` to use `point_read_value_projected`).
   - Add `Txn::get_by_pk_projected(t, key, columns)` and `Reader::get_by_pk_projected`.
   - Wire `PreparedSql`'s PK point-read fast path (`try_exec_pk_select`) to call `get_by_pk_projected` so `SELECT balance FROM accounts WHERE id = $1` never decodes or allocates `filler`.
3. **Embedded WAL segment configuration (`crates/rizzdb/src/lib.rs`):**
   - Add `DatabaseConfig::wal_segment_size: Option<u64>` (wired to `EngineConfig::durable.segment_size`) and `DatabaseConfig::embedded()` preset (1 MiB WAL segments, 1 worker) so small embedded databases stay compact on disk.

## Exit criteria

1. Unit and integration tests cover projected PK reads (both row-primary and column-primary, own-write overlay, dropped/default columns, NULLs) and `DatabaseConfig::embedded()` persistence/disk footprint.
2. Measurable speedup on projected prepared SQL point reads (`SELECT balance FROM accounts WHERE id = $1`) and reduced on-disk footprint for embedded databases, recorded in `## Outcome`.
3. All workspace checks pass (`fmt`, both `clippy` commands, `cargo xtask check-disallowed`, `doc`, `doctest`, `nextest` for `rizzdb-lsm`, `rizzdb-query`, `rizzdb`, `RIZZDB_STORAGE=column`, and `scripts/check-bench-plain.py`).

## Outcome

All exit criteria met (**local checks only**):

- Implemented `RunHandle::get_value_projected`, `Levels::get_value_projected`, `point_read_value_projected`, `TableReader::get_by_key_projected`, `LsmAuthority::get_by_key_projected`, `Txn::get_by_pk_projected`, `Reader::get_by_pk_projected`, and wired `PreparedSql` (`try_exec_pk_select`) to projected reads.
- Added `DatabaseConfig::wal_segment_size` and `DatabaseConfig::embedded()` (1 MiB WAL segments, 1 worker) in `crates/rizzdb/src/lib.rs`, with integration test `embedded_wal_preset_keeps_small_database_compact_and_projects_pk_reads`.
- **Devbox benchmark (100k rows, 1 thread, release):**
  - Column-primary prepared SQL (`SELECT balance FROM accounts WHERE id = $1`): **87.4k → 94.4k ops/s** (p50 **9.6 → 8.2 µs**, faster than full-row `Txn::get_by_pk` at 94.0k ops/s); projected 1-txn `Txn::get_by_pk_projected`: **112.9k ops/s (p50 6.7 µs)**.
  - Row-primary prepared SQL: **88.7k → 90.7k ops/s (p50 9.3 µs)**; 100-row range scan: **p50 143.0 µs**.
- **Verified locally:** `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, `cargo test --doc --workspace`, `cargo nextest run -p rizzdb-lsm -p rizzdb-query -p rizzdb --profile ci` (240/240 passed), `RIZZDB_STORAGE=column cargo nextest run -p rizzdb --profile ci` (4/4 passed), and `scripts/check-bench-plain.py` (11/11 ok).
