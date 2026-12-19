---
id: ISS-5qah
title: "Scope xtask ADR-0041 .cancel lint to rizzdb-txn receivers"
status: planned
priority: P2
milestone: MS-0031
depends: []
created: 2026-12-14
---

# ISS-5qah — Scope xtask ADR-0041 .cancel lint to rizzdb-txn receivers

## Goal

The `ADR-0041` hidden-method lint in `tools/xtask` currently matches bare `.cancel` tokens across
`rizzdb-query`, causing false positives on local `ExecCtx`/`BudgetGuard`/`CancelToken` fields and
methods unrelated to `rizzdb-txn`. Narrow the rule so it flags `rizzdb-txn` hidden methods without
rejecting legitimate `CancelToken::cancel` or query-layer cancellation helpers, add fixture
regression coverage in `tools/xtask`, and split the 84 KiB `tools/xtask/src/lint.rs` monolith into
focused per-domain modules under `tools/xtask/src/lint/`.
