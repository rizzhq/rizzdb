---
id: ISS-4fnw
title: "Add deterministic subsystem health report and production readiness rubric"
status: done
priority: P2
depends: []
created: 2026-12-23
closed: 2026-12-23
---

# ISS-4fnw — Add deterministic subsystem health report and production readiness rubric

## Goal

Establish an objective, repeatable subsystem health and production-readiness evaluation system across the 12 core crates: a deterministic telemetry script (`scripts/health-report.py`) measuring modularity, 60-token normalized DRY clone rates, static panic/FD hygiene, and file-verified oracle coverage across 13 disjoint subsystems, paired with a calibrated 1–10 BARS readiness/health rubric (`docs/readiness-rubric.md`) implementing the weakest-link (`min`) gate rule.

## Outcome

- Added [`scripts/health-report.py`](../../scripts/health-report.py) partitioning 100% of tracked core production `.rs` files (261 files, 192,734 prod LOC) across 13 disjoint subsystems, excluding inline `#[cfg(test|loom|shuttle)]` modules and `SUPPORT_FILES`, computing modularity (`prod_loc`, `>1.5k` files, `p95` fn LOC, `>100` LOC fns), 60-token normalized DRY clone rates (`dup_intra_pct`/`dup_cross_pct` + top duplicated file pairs), static panic/`unsafe`/`VfsReadFile` hygiene, a file-verified 7-column oracle matrix, and the transparent scale-invariant `Det-Struct` index (`--json`, `--subsystem`, `--check-coverage`).
- Added fast in-process unit tests in [`scripts/tests/health_report_test.py`](../../scripts/tests/health_report_test.py) (0.09s) verifying Rust lexing, inline test stripping, intra/cross clone detection, score monotonicity, 100% core file coverage, and live oracle path existence.
- Added [`docs/readiness-rubric.md`](../readiness-rubric.md) (indexed in [`docs/README.md`](../README.md)) defining the 8 dimensions, two-score action matrix (`Readiness = min(1..4)` vs. `Health = avg(5..8)`), calibrated 1–10 BARS anchors, `Det-Struct` formula, and the measured 13-subsystem baseline scorecard.

