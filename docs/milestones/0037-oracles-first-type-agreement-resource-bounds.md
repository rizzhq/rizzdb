---
id: MS-0037
title: "Oracles first: type agreement, resource bounds, benchmark baseline, deterministic executor"
status: planned
created: 2026-12-15
---

# MS-0037 — Oracles first: type agreement, resource bounds, benchmark baseline, deterministic executor

## Goal

Build the oracles that gate the rewrite before the rewrite starts, so the exit criterion of
the following milestones is a machine check instead of a blind audit with a zero-finding target
([target architecture](../target-architecture.md) section 7).

- Type and value agreement at the result boundary (`ISS-jazp`).
- Resource oracle: generated SQL under a hard allocator cap and a deadline (`ISS-vtqh`).
- Repeatable benchmark script with a baseline diff (`ISS-steg`).
- Seeded deterministic executor for engine concurrency (`ISS-z1aa`).

## Exit criteria

1. All four issues `done`.
2. Both new oracles run in `nightly.yml`, and each finds, on the commit before its fix, at least
   one representative of the defect classes of the `MS-0028` to `MS-0032` audits it targets
   (type and value: `ISS-8jzr`, `ISS-a7xc`; resources: `ISS-05x7`, `ISS-f2v5`, `ISS-pn1d`).
3. Every finding of the oracles on the current engine is fixed or filed.
4. `scripts/bench-smoke.py` reproduces the `MS-0032` performance protocol from the repository
   alone.

## Protocol

Criterion 2 is measured by running each oracle on the parent commit of the named fix and on the
fix itself. Performance: the four benchmark suites of `MS-0032` (`oltp-embedded`, `fts-probe`, `eshop-analytics`, `rizzdb-sqlbench`), same host, builds alternated, median per benchmark, a regression is more than 10% slower.

## Scope

In: the four issues, `nightly.yml` wiring, `docs/testing.md`. Out: the rest of `MS-0033`
(whole-engine simulator, stateful tests, continuous fuzzing, real-filesystem crashes), which
follows the restructuring.
