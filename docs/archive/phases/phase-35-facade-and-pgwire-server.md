# Phase 35 — Embedding facade (`rizzdb` crate) and standalone PostgreSQL wire server

- **Status:** Closed (2026-11-30; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), Section 4 ("Embedding Facade, Server & Network Protocol")

## Goal

Provide a clean public embedding crate (`crates/rizzdb`) that hides internal crates and `EngineInner`, offers ergonomic SQL execution, named/typed row access, owned sessions, online backup, and fallible close, and ships a zero-dependency PostgreSQL v3.0 wire protocol server (`rizzdb::server` + `rizzdb-server` binary).

This phase changes no storage, durability, or transaction-core concurrency code (the server delegates all transaction isolation and durability to `rizzdb-txn::Session` and `Engine`).

## Design decisions

1. **Zero-dependency PostgreSQL v3.0 wire protocol (`server.rs`):** implemented directly over `std::net::TcpListener` with one thread and one owned `rizzdb::Connection` (`rizzdb_txn::Session`) per client connection. Avoids adding an async runtime or external protocol crate while speaking standard PG v3.0 Simple Query (`'Q'`) protocol (`SSLRequest` → `'N'`, `StartupMessage`, `AuthenticationOk`, `ParameterStatus`, `BackendKeyData`, `RowDescription` with standard PG type OIDs, `DataRow`, `CommandComplete`, `ErrorResponse`, `ReadyForQuery('I'|'T')`, `Terminate`).
2. **Session & transaction lifecycle safety:** each connection owns at most one `OwnedTxn` when inside `BEGIN … COMMIT/ROLLBACK`. Disconnecting mid-transaction drops the `OwnedTxn`, rolling back uncommitted writes and immediately releasing its GC horizon pin.
3. **Clean shutdown:** `ServerHandle::shutdown()` stops accepting connections, waits for active connection threads to finish, and calls `Database::close()` (settling background maintenance and sealing the WAL).
4. **ADR 0026 compliance:** PostgreSQL OID mapping (`DataType::pg_oid`) and wire text formatting (`Value::pg_text`) live in `rizzdb-core/src/types.rs` so `crates/rizzdb` never matches `Decimal`/`Date`/`Timestamp` variants directly.

## Exit criteria

1. **Embedding facade (`crates/rizzdb`):** `Database` (`create`, `open`, `open_or_create`, `in_memory`, `execute`, `query`, `connect`, `backup`, `settle`, `close`), `DatabaseConfig`, `StorageKind`, `Connection` (explicit `begin`/`commit`/`rollback`), and `QueryRows` / `NamedRow` (named/typed column access).
2. **PostgreSQL v3.0 wire server (`crates/rizzdb/src/server.rs`, `src/bin/rizzdb-server.rs`):** handles `SSLRequest`, startup handshake, `SELECT` / `EXPLAIN` / `INSERT` / `UPDATE` / `DELETE` / `CREATE TABLE` / `CREATE INDEX` / `DROP INDEX`, `BEGIN` / `COMMIT` / `ROLLBACK`, `SET` / `SHOW`, error responses, concurrent TCP clients, disconnect rollback, and clean shutdown.
3. **Integration tests (`crates/rizzdb/tests/facade_and_server.rs`):** verify the embedding facade, online backup + reopen, and full TCP PostgreSQL v3.0 wire protocol sessions (handshake, DDL/DML/SELECT, transactions, disconnect rollback, concurrent clients, clean shutdown).
4. **No regression:** all workspace per-push checks (`fmt`, `clippy`, `xtask check-disallowed`, `doc`, `doctest`), `rizzdb` + `rizzdb-query` tests, and `scripts/check-bench-plain.py` pass.

## Outcome

All exit criteria met (**local checks only**):

- Added `DataType::pg_oid` and `Value::pg_text` in `crates/rizzdb-core/src/types.rs` (central ADR 0026 dispatch).
- Added workspace crate `crates/rizzdb` (`src/lib.rs`, `src/server.rs`, `src/bin/rizzdb-server.rs`) with zero new third-party runtime dependencies.
- Added integration tests in `crates/rizzdb/tests/facade_and_server.rs` covering the embedding facade (`DatabaseConfig`, `StorageKind::Column`, `Connection` commit/drop-rollback, `NamedRow` typed getters, online `backup` + reopen) and end-to-end TCP PostgreSQL v3.0 wire sessions (`SSLRequest`, startup, multi-statement DDL/DML, `SELECT` OIDs & NULLs, `BEGIN`/`ROLLBACK`, mid-transaction disconnect rollback, SQLSTATE `42P01`, `Terminate`, and `ServerHandle::shutdown`).
- Verified locally: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, `cargo test --doc --workspace`, `cargo nextest run -p rizzdb -p rizzdb-query --profile ci` (94/94 passed), `RIZZDB_STORAGE=column cargo nextest run -p rizzdb --profile ci` (2/2 passed), and `scripts/check-bench-plain.py` (11 commands ok).
