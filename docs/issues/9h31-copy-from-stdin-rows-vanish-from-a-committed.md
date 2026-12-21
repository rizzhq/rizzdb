---
id: ISS-9h31
title: "COPY FROM STDIN rows vanish from a committed transaction after a first-statement lock-wait retry"
status: planned
priority: P0
depends: []
created: 2026-12-21
---

# ISS-9h31 — COPY FROM STDIN rows vanish from a committed transaction after a first-statement lock-wait retry

## Goal

Reported as finding 3 of the [2026-12-21 review](../reviews/2026-12-21-claude.md).

Inside `BEGIN`, `COPY ... FROM STDIN` does not mark the transaction snapshot as used
(`crates/rizzdb-server/src/protocol.rs:2755-2800` never sets `txn_snapshot_used`). If the next
statement waits on a row lock and the holder commits, the server treats it as the first statement
of the transaction (`protocol.rs:2886-2889`), calls `Txn::rollback_to_fresh_snapshot`
(`crates/rizzdb-txn/src/txn/mod.rs:641-655`), which clears the whole write set, and re-runs only
that statement. `COPY 3` was reported, `COMMIT` succeeds, and the copied rows are gone:
`cl_acct=[(1, 91)] cl_audit=[]`.

The same retry mechanism also drops `SAVEPOINT` state (`ROLLBACK TO SAVEPOINT` then hits the
assert at `txn/mod.rs:978`, [`TXN-savepoint-retry-panic.py`](../reviews/2026-12-21-claude/TXN-savepoint-retry-panic.py))
and keeps the old `TxnId`, which produces spurious `40P01` deadlocks with three or more sessions
on one row ([`TXN-spurious-deadlock.py`](../reviews/2026-12-21-claude/TXN-spurious-deadlock.py)).

Reproducer: [`TXN-copy-lost-on-lock-retry.py`](../reviews/2026-12-21-claude/TXN-copy-lost-on-lock-retry.py).

When this closes: the first-statement retry is taken only when the transaction provably holds no
state (derived from the `Txn` itself — empty write set, no savepoints, no staged DDL, no locks —
not from a hand-maintained session flag), every statement kind that touches the transaction
blocks the retry, and regression tests cover `COPY`, `SAVEPOINT`, and DDL followed by a lock-wait
conflict.
