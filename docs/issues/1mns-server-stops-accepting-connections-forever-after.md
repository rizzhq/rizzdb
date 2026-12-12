---
id: ISS-1mns
title: "Server stops accepting connections forever after one accept error (fd exhaustion)"
status: planned
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-12
---

# ISS-1mns — Server stops accepting connections forever after one accept error (fd exhaustion)

## Goal

Findings 5 and 14 of the [2026-12-12-claude review](../reviews/2026-12-12-claude.md). The accept loop in `crates/rizzdb-server/src/lib.rs` ends on any `accept`
error (`Err(_) => break`; the metrics listener does the same). Under `RLIMIT_NOFILE=48`, opening
80 client sockets and closing them all left the process alive but refusing every later connection
(`Connection refused`) until restarted. `EMFILE`/`ENFILE`/`ECONNABORTED` are transient and each
connection holds two descriptors, so an ordinary connection burst can trigger it.

Additionally (Finding 14), safe server defaults should bound pre-auth connections separately from
authenticated slots, enable sensible default `idle_in_txn_timeout` / connection timeouts so idle
clients cannot pin snapshots indefinitely, and bound per-connection prepared-statement memory.

When this closes, transient accept errors are logged and retried with backoff, only shutdown ends
the loop, safe server resource-bound defaults are active (documented in `ADR-0055` amendment), and
tests cover descriptor exhaustion followed by recovery plus pre-auth/prepared-statement bounds.
Reproducer: `docs/reviews/2026-12-12-claude/server_liveness.py accept-emfile`.
