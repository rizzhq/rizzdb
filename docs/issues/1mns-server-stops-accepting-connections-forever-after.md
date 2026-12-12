---
id: ISS-1mns
title: "Server stops accepting connections forever after one accept error (fd exhaustion)"
status: planned
priority: P0
depends: []
created: 2026-12-12
---

# ISS-1mns — Server stops accepting connections forever after one accept error (fd exhaustion)

## Goal

Finding 5 of the [2026-12-12-claude review](../reviews/2026-12-12-claude.md). The accept loop in `crates/rizzdb-server/src/lib.rs` ends on any `accept`
error (`Err(_) => break`; the metrics listener does the same). Under `RLIMIT_NOFILE=48`, opening
80 client sockets and closing them all left the process alive but refusing every later connection
(`Connection refused`) until restarted. `EMFILE`/`ENFILE`/`ECONNABORTED` are transient and each
connection holds two descriptors, so an ordinary connection burst can trigger it.

When this closes, transient accept errors are logged and retried with backoff, only shutdown ends
the loop, and a test covers descriptor exhaustion followed by recovery. Reproducer:
`docs/reviews/2026-12-12-claude/server_liveness.py accept-emfile`.
