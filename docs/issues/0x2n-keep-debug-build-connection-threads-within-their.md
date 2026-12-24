---
id: ISS-0x2n
title: "Keep debug-build connection threads within their stack at the parser's depth limits"
status: done
priority: P2
milestone: MS-0024
depends: []
created: 2026-12-14
closed: 2026-12-24
---

# ISS-0x2n — Keep debug-build connection threads within their stack at the parser's depth limits

## Goal

Found by the MS-0032 closeout audit ([review](../reviews/2026-12-14-claude.md)) (resource domain). In a debug build a connection thread (2 MiB stack)
overflows below the parser's own limits: about 60 nested derived tables, 180 `||` operands, or 200
arithmetic or cast operands abort the server. A release server handles every shape up to the
limits (verified at 256 operators, and at 60 nested derived tables, past which the nesting limit
rejects the statement), so this affects debug builds and
debug-built tests only.

Done when debug builds survive every shape the limits admit (bigger connection stacks, or fewer
frames per level), with a test at each limit.

## Outcome

- Configured an 8 MiB thread stack under `#[cfg(debug_assertions)]` on `rizzdb-conn-{pid}` worker
  threads in `crates/rizzdb-server/src/reactor.rs` (matching `rizzdb-portal` workers).
- Added over-the-wire debug-build regression test
  `runtime_ops::connection_thread_survives_parser_depth_limits_in_debug_builds` exercising 60
  nested derived tables, 180 `||` concatenation operands, 200 `+` arithmetic operands, and 200
  chained casts.
- Verified with full `scripts/check-closeout.py --pre-push`.

