---
id: ISS-hktr
title: "Pilot Hegel for stateful property tests against proptest"
status: planned
priority: P2
milestone: MS-0033
depends: []
created: 2026-12-14
---

# ISS-hktr — Pilot Hegel for stateful property tests against proptest

## Goal

Hegel (`hegeltest` crate, https://hegel.dev, MIT, beta 0.54.x, from Hypothesis authors at
Antithesis) offers Hypothesis-style internal shrinking (more robust than `proptest` value trees
for dependent generators such as `prop_flat_map` operation sequences), a failure database,
a targeting phase, built-in stateful testing (`#[hegel::state_machine]`, `#[rule]`,
`#[invariant]`), and a path to running the same tests under Antithesis. Risks: beta API churn
(weekly releases with breaking changes), a native FFI engine layer, ~15 extra dev-only
dependencies, and integration with `rizzdb-seed` / `RIZZDB_SEED=` reproduction.

When this closes: `hegeltest` is pinned (`=0.54.x`) as a dev-dependency of one crate; one new
stateful test (multi-transaction MVCC with crash/reopen against `rizzdb-model`) and 2–3 ported
existing `proptest` tests run in `[profile.ci]` with `RIZZDB_SEED=` reproduction; an evaluation
compares against `proptest` on bugs found with injected defects, minimal counterexample size,
runtime, and compile time; the outcome is an ADR deciding adopt / keep piloting / reject (no
broad migration in this issue).
