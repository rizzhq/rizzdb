---
id: ISS-htvw
title: "Regex operators abort or pin the server: parser stack overflow and uncancellable backtracking"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-12
closed: 2026-12-12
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

## Behavior

- Replace the recursive backtracking regex matcher in `crates/rizzdb-query/src/sql/expr_eval.rs`
  with a dedicated zero-dependency, non-recursive Thompson NFA engine in
  `crates/rizzdb-query/src/sql/regex.rs`:
  - **Iterative parser & compiler** (explicit stacks, zero recursion): enforces
    `MAX_REGEX_NESTING = 64`, `MAX_REGEX_PATTERN_BYTES = 64 KiB`, and `MAX_REGEX_STATES = 4096`,
    returning `Error::InvalidRegularExpression` (`SQLSTATE 2201B`) on deeply nested or oversized
    patterns without overflowing the thread stack.
  - **Guaranteed $O(n \cdot m)$ linear-time sparse-set NFA simulation:** immune to catastrophic
    backtracking (`(a*)*b`, `(a+)+b`, `((a*)*)*b` over 30k+ chars complete in milliseconds instead
    of hanging), with epsilon-cycle deduplication (`seen[pc] == gen`).
  - **Performance:** small thread-local compiled-pattern cache (64 entries), zero per-character
    heap allocations, ASCII fast path, and required literal-prefix prefilter (`str::find`).
  - **Cooperative cancellation:** polls `crate::budget::check_cancel()` during compilation and
    every 256 characters of matching so huge inputs honour `statement_timeout` and `CancelRequest`.
  - Supports POSIX ERE constructs (`^`, `$`, `.`, `*`, `+`, `?`, `*?`/`+?`/`??`, `{m,n}`, `(...)`,
    `(?:...)`, `|`, `[...]`/`[^...]` incl. leading `]`, `\d`/`\D`/`\w`/`\W`/`\s`/`\S`/`\t`/`\n`/`\r`),
    rejects unsupported backreferences (`\1`–`\9`) cleanly with `2201B`.

## Tests

- Unit tests in `crates/rizzdb-query/src/sql/regex.rs` covering:
  - Stack-overflow reproducer (`repeat('(', 200_000)` → `InvalidRegularExpression`, no crash).
  - Catastrophic backtracking reproducers (`repeat('a', 30_000) ~ '(a*)*b'`, `(a+)+b`, `((a*)*)*b`,
    `a?^30 a^30` → complete in < 50 ms with exact result).
  - Cooperative cancellation (`with_query_control` pre-cancelled / expired deadline returns
    `Error::QueryCancelled`).
  - POSIX semantics & edge cases (anchors, alternation with empty branches, `[]a]`, `[^]a]`,
    `{m,n}` bounds, case-insensitive ASCII + Unicode, literal-prefix fast path, invalid syntax
    `2201B` cases, state-cap rejection of `a{100000}`).
- SQL + `pgwire` regression tests verifying `SELECT 'a' ~ repeat('(', 200000)` returns `2201B`
  and `SELECT repeat('a', 30000) ~ '(a*)*b'` returns `false` promptly without hanging.

## Outcome

Delivered as specified (local checks: `cargo clippy --workspace --all-targets -- -D warnings`,
`cargo xtask check-disallowed`, `scripts/records.py check`, and `rizzdb-query` + `rizzdb-server`
CI nextest suites passed with 0 warnings):

- Replaced the recursive backtracking regex matcher in `crates/rizzdb-query/src/sql/expr_eval.rs`
  with a zero-dependency, non-recursive Thompson NFA engine in
  `crates/rizzdb-query/src/sql/regex.rs`:
  - Explicit-stack parser and compiler with hard caps (`MAX_REGEX_NESTING = 64`,
    `MAX_REGEX_PATTERN_BYTES = 64 KiB`, `MAX_REGEX_NODES = 4096`, `MAX_REGEX_STATES = 4096`,
    `MAX_REPEAT_BOUND = 1024`), returning `Error::InvalidRegularExpression` (`SQLSTATE 2201B`) on
    malformed, deeply nested, or oversized patterns without stack recursion.
  - Sparse-set $O(n \cdot m)$ Thompson NFA simulation with epsilon-cycle deduplication,
    thread-local 64-entry compiled-pattern LRU cache, zero per-character allocations, ASCII fast
    path, and literal-prefix prefilter.
  - Cooperative `budget::check_cancel()` checks during compilation and every 256 characters.
- Added unit tests (`deeply_nested_pattern_returns_2201b_without_stack_overflow`,
  `catastrophic_backtracking_patterns_finish_in_linear_time` finishing 30k-char `(a*)*b`/`(a+)+b`/
  `((a*)*)*b` in 50 ms debug, `regex_respects_cooperative_cancellation_and_deadline`,
  `posix_constructs_bounds_and_validation`) and `pgwire_regex_adversarial_liveness_and_2201b`.


