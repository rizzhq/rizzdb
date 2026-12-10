---
id: ISS-0cx5
title: "Database::close shutdown leak, pgwire security/protocol hardening, and rizzdb-server crate split"
status: done
priority: P0
milestone: MS-0019
depends: []
split-from: ISS-xre9
created: 2026-12-09
adrs: [ADR-0041]
closed: 2026-12-10
---

# ISS-0cx5 — Database::close shutdown leak, pgwire security/protocol hardening, and rizzdb-server crate split

## Goal

Fix the public embedding shutdown bug, lock down `pgwire` security and protocol state-machine
defects reported by Astra ([finding #3](../reviews/2026-12-09-astra.md)), Fable
([findings E4, F2–F3](../reviews/2026-12-09-fable.md)), and Carbon
([finding D11](../reviews/2026-12-09-carbon.md)), and separate the wire server into its own crate
above `rizzdb`:

1. **`Database::close(self)` shutdown & `LOCK` leak (Carbon D11.1 / Fable E4):**
   `Database::close` currently returns `Ok(())` without closing the engine, sealing the WAL,
   stopping workers, or releasing `LOCK` whenever any `PreparedStatement` or `Connection` still
   holds an `Arc<Engine>`. Make `Database::close` explicitly shut down the shared engine state and
   release `LOCK` (causing subsequent operations on surviving handles to fail cleanly with
   `Error::Closed`).
2. **Network security & DoS bounds in `pgwire` (Carbon D11.2–D11.3, D11.5 / Fable F2–F3):**
   - Disable `BACKUP TO '<path>'` over `pgwire` by default (or gate it behind an explicit
     configured backup root directory with canonicalized containment check).
   - Cap pre-auth/startup packet allocations to `64 KiB` and read message bodies incrementally or
     under explicit read/write deadlines (closing the `--connection-timeout-secs` stalled-byte
     bypass and stalled-receiver MVCC horizon pin).
   - Clear `O_NONBLOCK` (`tcp.set_nonblocking(false)`) on accepted client sockets so macOS/`*BSD`
     connections do not busy-spin at 100% CPU.
   - Buffer partial 4-byte startup length prefixes across `SO_RCVTIMEO` ticks; handle `SSLRequest`
     before `max_connections` rejection; fix length-leaking `zip` in `constant_time_eq` and avoid
     requiring plaintext `--password` on argv (support env var / file).
3. **`pgwire` transaction state machine & wire-type fidelity (Carbon D11.4–D11.5 / Astra #3):**
   - Reject unsupported transaction/session commands (`ROLLBACK TO SAVEPOINT`, `SAVEPOINT`,
     `BEGIN ISOLATION LEVEL SERIALIZABLE`, `BEGIN ... READ ONLY`, unsupported `SET`) with explicit
     PostgreSQL SQLSTATE `0A000` (`feature_not_supported`) errors instead of silently rolling back
     the transaction or running RW Snapshot Isolation.
   - Enforce `25P02` (`in_failed_sql_transaction`) across `Parse`, `Bind`, and `Describe`.
   - Destroy suspended portals on `COMMIT`/`ROLLBACK` (and bound portal memory under
     `QueryMemoryPool`).
   - Add `DataType::from_pg_oid(1700)` for `Decimal`, and derive `RowDescription` OIDs from bound
     expression types so empty results and `LIMIT 0` match non-empty result types (Astra #3).
4. **Extract `rizzdb-server` crate (`ADR-0041` amendment):** Move `crates/rizzdb/src/server/`,
   `metrics.rs`, and the `rizzdb-server` binary into `crates/rizzdb-server` depending on `rizzdb`
   so embedded consumers never compile `pgwire`/`tls` server code and server dependencies remain
   cleanly layered.

When this closes: all items above have deterministic fast/suite regression tests (including
malformed-frame / partial-read / `25P02` / `SAVEPOINT` / empty-result OID / `Database::close`
with live `PreparedStatement`), `rizzdb-server` builds cleanly as a separate crate, and `ADR-0041`
/ `README.md` are updated.

## Outcome

- **`Database::close(self)` shutdown & `LOCK` leak (`rizzdb-txn`, `rizzdb`):**
  - Made `Engine::closed` atomic and added `Engine::close_shared(&self)` and `Engine::is_closed(&self)`
    so shared facade handles can idempotently shut down workers, persist dirty FTS/JSON bitmaps,
    and seal the WAL.
  - Changed `PreparedStatement` and `Connection` to hold `Weak<Engine>` (dropping idle strong
    `Arc<Engine>` / `Session` clones). `Database::close(self)` now always shuts down the engine
    and releases `LOCK` immediately even when `PreparedStatement` or idle `Connection` handles
    remain in scope; subsequent calls on surviving handles return `Error::Closed`. Active
    uncommitted `OwnedTxn`s still preserve ADR-0039 decision 4 while immediately observing
    `Error::Closed` on commit and releasing `LOCK` upon drop.
  - `ServerHandle::shutdown` now drops `ServerRuntime` before closing `Database`, releasing `LOCK`
    immediately on server stop.
- **`pgwire` security & DoS bounds (`crates/rizzdb-server`):**
  - Disabled `BACKUP TO '<path>'` over `pgwire` by default (`0A000`); enabled only when
    `ServerConfig::backup_root` / `--backup-root` is set, with NUL/`..` rejection and pre- and
    post-creation canonicalized containment checks.
  - Added `MAX_STARTUP_MESSAGE_LEN` (`64 KiB`) for startup and pre-auth `PasswordMessage`,
    replaced upfront `vec![0u8; len]` with incremental `8 KiB` chunked reading, enforced frame
    body read deadlines (closing stalled-byte timeout bypass) and socket write timeouts (closing
    stalled-receiver MVCC pin), and cleared `O_NONBLOCK` (`tcp.set_nonblocking(false)`) on accepted
    client and metrics sockets.
  - Buffered partial 4-byte startup length prefixes across `SO_RCVTIMEO` ticks; handled
    `SSLRequest` cleanly (`'N'`) before `53300` rejection under `max_connections` via bounded
    rejection concurrency; fixed length-leaking `zip` in `constant_time_eq`; added
    `--password-file`, `RIZZDB_PASSWORD`, `--backup-root`, and `--statement-timeout-secs` to
    `rizzdb-server` CLI.
- **`pgwire` transaction state machine & wire types (`rizzdb-server`, `rizzdb-core`, `rizzdb-query`):**
  - Rejected unsupported `BEGIN` modes (`SERIALIZABLE`, `READ ONLY`, `READ COMMITTED`),
    `SAVEPOINT`/`RELEASE`/`ROLLBACK TO SAVEPOINT`, and unsupported `SET` statements with SQLSTATE
    `0A000` (while keeping benign driver `SET` parameters and PostgreSQL-compatible nested `BEGIN`
    notice).
  - Enforced `25P02` across `Parse`, `Bind`, `Describe`, and `Execute` (permitting only
    `ROLLBACK`/`COMMIT` to terminate an aborted transaction).
  - Cleared suspended portals on `COMMIT`, `ROLLBACK`, `mark_error()`, and `DISCARD ALL`, and
    added `QueryMemoryPool::reserve` (`MemoryReservation`) + `estimate_result_set_bytes` to meter
    suspended portal `ResultSet`s while retained.
  - Added `DataType::from_pg_oid(1700)` for `Decimal` (with exact-scale text decoding when
    uninferred) and wired `infer_empty_meta` to `describe::infer_expr_type_in_meta` and
    `describe::agg_output_type` so empty results and `LIMIT 0` emit identical `RowDescription` OIDs
    to non-empty hits.
- **`rizzdb-server` crate split (`ADR-0041` amended):**
  - Extracted `crates/rizzdb-server` (server library, `rizzdb-server` binary, `tls` feature, and
    `pgwire` integration suite) above `rizzdb`; removed `rustls`/`rustls-pki-types` from `rizzdb`
    (`DatabaseMetrics` stays in `rizzdb` for embedded consumers, `rizzdb-otel`, and
    `rizzdb-demo-shop`).
  - Updated `Cargo.toml`, `WORKSPACE_DAG`, `tests/fixtures/deps/edges.txt`,
    `.github/workflows/pg-drivers.yml`, `.github/workflows/eshop-crossdb.yml`,
    `scripts/test-pg-drivers.py`, `ADR-0041`, and `README.md`.
- **Verification:** `cargo nextest run -p rizzdb -p rizzdb-server` (all tests passed, including 6
  new `ISS-0cx5` regression tests), `cargo check -p rizzdb --no-default-features --all-targets`,
  `cargo check -p rizzdb-server --no-default-features --all-targets`, `scripts/check-scripts.py`,
  `scripts/check-closeout.py --pre-push`, and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`.
