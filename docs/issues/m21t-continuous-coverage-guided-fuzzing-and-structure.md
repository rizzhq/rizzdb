---
id: ISS-m21t
title: "Continuous coverage-guided fuzzing and structure-aware SQL fuzz target"
status: planned
priority: P1
milestone: MS-0033
depends: []
created: 2026-12-14
---

# ISS-m21t — Continuous coverage-guided fuzzing and structure-aware SQL fuzz target

## Goal

`nightly.yml` runs `scripts/fuzz-smoke.py` for 5 s per target over 9 `cargo-fuzz` targets: a
regression smoke check, not fuzzing that finds new bugs. The corpus grows only by hand, there is
no coverage report, and `sql_frontend` fuzzes raw bytes, so few inputs get past the parser into
binding, planning, and execution.

When this closes: coverage-guided fuzzing runs continuously (ClusterFuzzLite/OSS-Fuzz or a
scheduled multi-hour job on the dedicated bench host, never the production demo) with corpus
minimization and persistence, crash triage into issues, and a per-target coverage report; a
structure-aware SQL target generates valid statement ASTs via `arbitrary` and executes them
against an in-memory engine checking for panics, bound violations, and (where possible)
differential results; new crashes become committed corpus regressions.
