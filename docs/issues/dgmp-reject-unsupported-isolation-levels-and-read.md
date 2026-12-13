---
id: ISS-dgmp
title: "Reject unsupported isolation levels and read-only mode across startup parameters, options, and SET statements"
status: planned
priority: P1
milestone: MS-0024
depends: []
created: 2026-12-13
---

# ISS-dgmp — Reject unsupported isolation levels and read-only mode across startup parameters, options, and SET statements

## Goal

RizzDB executes **Snapshot Isolation** (`REPEATABLE READ` with first-committer-wins) and does not
implement `SERIALIZABLE` (SSI; post-v1 `ISS-0023`), `READ COMMITTED`, `READ UNCOMMITTED`, or
`READ ONLY` transactions. The engine must never silently downgrade a client's requested isolation
level or read-only mode.

Today:
- `BEGIN ISOLATION LEVEL ...` and `SET TRANSACTION ...` already reject `SERIALIZABLE`,
  `READ COMMITTED`, `READ UNCOMMITTED`, and `READ ONLY` with `0A000` (`Error::Unsupported`).
- However, `SessionGucs::from_startup` in `crates/rizzdb-server/src/protocol.rs` discards errors
  from `set_param` (`let _ = gucs.set_param(k, Some(v));`) and ignores the PostgreSQL startup
  `options` parameter (`PGOPTIONS="-c default_transaction_isolation=serializable"` /
  `--default_transaction_read_only=on`). A client requesting `SERIALIZABLE` or `READ ONLY` via
  connection-string startup parameters connects cleanly and silently runs read-write Snapshot
  Isolation.
- In addition, `SET default_transaction_isolation = 'repeatable read'`,
  `SET TRANSACTION ISOLATION LEVEL REPEATABLE READ`, and
  `SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL REPEATABLE READ` are rejected
  uniformly with unsupported isolation levels instead of matching `BEGIN ISOLATION LEVEL REPEATABLE READ`.

When this issue closes:
1. `pgwire` startup fails the handshake with `0A000` (`Error::Unsupported`) whenever
   `StartupMessage` parameters or `options` (`-c key=val` / `--key=val`) request an unsupported
   isolation level (`serializable`, `read committed`, `read uncommitted`), `default_transaction_read_only=on`,
   or `transaction_read_only=on` — never silently downgrading.
2. Explicit `REPEATABLE READ` (and `READ WRITE` / `default_transaction_read_only = off`) is accepted
   consistently across `StartupMessage`, `options`, `BEGIN` / `START TRANSACTION`,
   `SET TRANSACTION`, `SET SESSION CHARACTERISTICS`, and `SET default_transaction_isolation` /
   `SET transaction_isolation`, while every other isolation level or `READ ONLY` fails with `0A000`
   across both `rizzdb-server` (`pgwire`) and embedded `Connection`.
3. Regression tests cover startup parameters, `PGOPTIONS` (`options`), `SET`, `SET TRANSACTION`,
   `SET SESSION CHARACTERISTICS`, and `BEGIN` for both accepted (`REPEATABLE READ`) and rejected
   (`SERIALIZABLE`, `READ COMMITTED`, `READ ONLY`) cases.
