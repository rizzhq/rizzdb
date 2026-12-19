---
id: ISS-stkb
title: "Measure test strength: mutation testing and coverage of recovery and error paths"
status: planned
priority: P2
milestone: MS-0033
depends: []
created: 2026-12-14
---

# ISS-stkb — Measure test strength: mutation testing and coverage of recovery and error paths

## Goal

We count tests (136k test LOC vs. 184k production LOC) but do not measure how strong they
are. There is no coverage report and no mutation testing, so we cannot tell which recovery and
error-handling branches no test exercises or which code changes no assertion detects.

When this closes: `cargo llvm-cov` reports branch coverage for `rizzdb-log`, `rizzdb-txn`,
`rizzdb-lsm`, `rizzdb-store`, and `rizzdb-exec` spill/recovery paths (fast + diff tiers), with
recovery and error paths listed; `cargo-mutants` runs on those crates (scheduled, not per push)
with surviving mutants triaged into new tests or issues; a baseline of covered branches and mutant
kill rate is recorded for later milestones.
