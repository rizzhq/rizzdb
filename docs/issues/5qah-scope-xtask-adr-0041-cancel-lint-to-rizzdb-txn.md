---
id: ISS-5qah
title: "Scope xtask ADR-0041 .cancel lint to rizzdb-txn receivers"
status: done
priority: P2
milestone: MS-0031
depends: []
created: 2026-12-14
closed: 2026-12-19
---

# ISS-5qah — Scope xtask ADR-0041 .cancel lint to rizzdb-txn receivers

## Goal

The `ADR-0041` hidden-method lint in `tools/xtask` currently matches bare `.cancel` tokens across
`rizzdb-query`, causing false positives on local `ExecCtx`/`BudgetGuard`/`CancelToken` fields and
methods unrelated to `rizzdb-txn`. Narrow the rule so it flags `rizzdb-txn` hidden methods without
rejecting legitimate `CancelToken::cancel` or query-layer cancellation helpers, add fixture
regression coverage in `tools/xtask`, and split the 84 KiB `tools/xtask/src/lint.rs` monolith into
focused per-domain modules under `tools/xtask/src/lint/`.

## Outcome

Delivered as specified (local gates: `cargo test -p xtask` 20/20 passing, uncached
`cargo xtask check-disallowed` passing with `18/18` hidden-call fixture lines, and
`scripts/check-closeout.py --pre-push`):

- Split the 2,272-line `tools/xtask/src/lint.rs` monolith into focused modules under
  `tools/xtask/src/lint/` (`mod.rs`, `query_rules.rs`, `safety_rules.rs`, `deps_rules.rs`,
  `runner.rs`, `tests.rs`) preserving every rule and fixture check.
- Narrowed the `ADR-0041` `.cancel` / `::cancel` check in `tools/xtask/src/lint/deps_rules.rs` so
  it requires a call (`(` or turbofish — never flagging field reads like `ctx.cancel` /
  `self.cancel`) and permits query-layer cancellation types/receivers (`CancelToken`, `ExecCtx`,
  `QueryControl`, `BudgetGuard`, `*ctx`/`*token`/`*budget`/`*guard`/`*control`) while continuing
  to flag `rizzdb-txn` subscription cancellation calls (`sub.cancel()`, `S::cancel(sub)`,
  `get_sub().cancel()`).
- Added regression cases in `tests/fixtures/deps/hidden_calls.rs` and unit test
  `hidden_calls_scopes_cancel_to_non_query_calls` in `tools/xtask/src/lint/tests.rs`.

