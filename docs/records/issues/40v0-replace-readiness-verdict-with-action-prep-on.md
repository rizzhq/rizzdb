---
id: IS-40v0
title: "Replace readiness Verdict with Action, Prep-on-touch process, and xtask health ratchet"
status: done
priority: P2
depends: []
created: 2026-12-25
closed: 2026-12-25
---

# IS-40v0 — Replace readiness Verdict with Action, Prep-on-touch process, and xtask health ratchet

## Goal

Once all core subsystems crossed `Readiness >= 7.0`, the `Verdict` column in
[Production Readiness Rubric](../../project/readiness-rubric.md) degraded into all `Keep`, its
matrix had an unmapped gap at `Health ∈ [6.0, 7.0)` while ignoring `Det-Struct` (hiding 3.9–4.9
hotspots behind `Keep`), self-graded BARS scores only drifted upward, and there was no CI ratchet
to stop quiet structural regressions.

Make production readiness lean and actionable long-term:
1. Replace `Verdict` with a gap-free `Action` matrix (`Rewrite` / `Harden` / `Prep on touch` /
   `Steady`) incorporating `Det-Struct` and strip changelog prose from the `Action` column
   (release sequencing stays in [Roadmap](../../project/roadmap.md)).
2. Add a deterministic structural ratchet (`cargo xtask health --check` / `--update-baseline`
   against [`docs/project/health-baseline.json`](../../project/health-baseline.json)) enforced on
   every push (`--pre-push` and `ci.yml`).
3. Codify **Prep on touch** (at milestone activation), **no self-graded BARS bumps** (only
   independent reviews or newly verified oracle classes raise `Readiness`), and **no hardcoded
   counts of enumerable workspace items** in living docs across
   [Development Process](../../project/development-process.md), [`AGENTS.md`](../../../AGENTS.md),
   and [`scripts/records.py`](../../../scripts/records.py).

## References

- `n/a` (repository governance & `xtask` tooling change).

## Outcome

- Added `cargo xtask health --check` (coverage + oracle paths + ratchet against
  [`docs/project/health-baseline.json`](../../project/health-baseline.json): fails on any new
  `> 1,500`-LOC file or `Det-Struct` drop `> 0.2`), `cargo xtask health --update-baseline`, and
  dynamic `CORE_CRATES.len()` reporting in [`tools/xtask/src/health.rs`](../../../tools/xtask/src/health.rs)
  and [`tools/xtask/src/main.rs`](../../../tools/xtask/src/main.rs) with unit tests.
- Wired `cargo xtask health --check` into [`.github/workflows/ci.yml`](../../../.github/workflows/ci.yml),
  [`scripts/check-closeout.py`](../../../scripts/check-closeout.py), and
  [`scripts/tests/check_closeout_test.py`](../../../scripts/tests/check_closeout_test.py).
- Updated [Production Readiness Rubric](../../project/readiness-rubric.md) (`Verdict` → `Action`),
  [Development Process](../../project/development-process.md) (including the no-hardcoded-counts
  convention), [`AGENTS.md`](../../../AGENTS.md), and [`scripts/records.py`](../../../scripts/records.py).
- Verified locally with `scripts/check-scripts.py`, `cargo xtask check-disallowed`,
  `scripts/records.py check`, `cargo test -p xtask`, and `scripts/check-closeout.py --pre-push`.
