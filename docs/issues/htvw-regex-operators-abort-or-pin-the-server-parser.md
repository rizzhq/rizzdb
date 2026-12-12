---
id: ISS-htvw
title: "Regex operators abort or pin the server: parser stack overflow and uncancellable backtracking"
status: planned
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-12
---

# ISS-htvw — Regex operators abort or pin the server: parser stack overflow and uncancellable backtracking

## Goal

Finding 3 of the [2026-12-12-claude review](../reviews/2026-12-12-claude.md). The hand-written regex engine behind `~`, `~*`, `!~`, `!~*`
(`crates/rizzdb-query/src/sql/expr_eval.rs`, `parse_regex_alt` / `regex_match_node`) has no depth
limit and no cancellation or step budget:

- `SELECT 'a' ~ repeat('(', 200000)` overflows the connection thread's stack; the runtime aborts
  the whole `rizzdb-server` process ("has overflowed its stack"), dropping every session.
- `SELECT repeat('a', 30000) ~ '(a*)*b'` pins a core indefinitely. With
  `--statement-timeout-secs 3` and a `CancelRequest` at 6 s the statement was still running at
  20 s; 128 such sessions take every connection slot.

When this closes, a pattern of any shape returns a result or a clean error (`2201B` / `54001` /
`57014`) within the statement timeout, honours `CancelRequest`, and cannot abort the process.
Reproducer: `docs/reviews/2026-12-12-claude/server_liveness.py regex-stack` / `regex-cpu`.
