---
id: ISS-0cx5
title: "Database::close shutdown leak, pgwire security/protocol hardening, and rizzdb-server crate split"
status: planned
priority: P0
milestone: MS-0019
depends: []
split-from: ISS-xre9
created: 2026-12-09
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
