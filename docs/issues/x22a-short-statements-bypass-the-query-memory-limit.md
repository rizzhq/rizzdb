---
id: ISS-x22a
title: "Short statements bypass the query memory limit: exponential parser AST and uncapped replace()"
status: planned
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-12
---

# ISS-x22a — Short statements bypass the query memory limit: exponential parser AST and uncapped replace()

## Goal

Finding 6 of the [2026-12-12-claude review](../reviews/2026-12-12-claude.md). Three statement shapes escape the memory limit or the statement timeout,
with `--query-memory-limit-mb 64 --statement-timeout-secs 5`:

- **Parser:** `IS [NOT] TRUE/FALSE`, `BETWEEN` and `IN (...)` clone their left operand
  (`crates/rizzdb-sql/src/parser.rs`), while each parenthesis level adds only 1 to
  `MAX_EXPR_DEPTH = 64`, so nesting doubles the AST per level. `SELECT (((true IS TRUE) IS TRUE) ...)`
  nested 20 / 22 / 24 deep (204 / 224 / 244 bytes of SQL) peaked at 826 MiB / 3.1 GiB / 12.3 GiB
  RSS and ran 2 / 8.5 / 33 s; depth 26 exceeds the 15 GiB test host. The memory is not returned
  after the statement ends.
- **`replace()`:** `SELECT length(replace(repeat('a',1000000),'a',repeat('b',4000)))` peaked at
  7.6 GiB before the statement timeout fired; `repeat` is capped at 1 MiB but its output feeds the
  uncapped `replace` (`crates/rizzdb-query/src/sql/expr_eval.rs`).

- **No cancellation between rows:** `SELECT sum(length(replace(repeat('a',1000000),'a',repeat('b',1000)))) FROM h`
  over 20,000 rows ran at 100% CPU for 10 minutes (2 GiB RSS) under the 5 s statement timeout
  until the probe killed the server; the deadline is not checked while scalar expressions are
  evaluated row by row.

One short statement per connection is enough for the OOM killer to take the server.
When this closes, parsing costs O(statement length) (no operand cloning, or a node budget), scalar
string results are capped and charged to `QueryMemoryPool`, and both shapes return a clean error.
Reproducer: `docs/reviews/2026-12-12-claude/server_liveness.py parser-blowup` / `replace-mem`.
