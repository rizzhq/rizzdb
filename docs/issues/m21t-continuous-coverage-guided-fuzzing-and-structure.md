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
no coverage report, `sql_frontend` fuzzes raw bytes so few inputs get past the parser into binding,
planning, and execution, and post-`MS-0039`/`MS-0041` binary formats (`.blb` out-of-row blobs,
`rizzdb-exec` operator spill files, and `rizzdb-txn` chunked write-set spill) have no fuzz targets
while `manifest_decoder` seeds omit populated `index_segments` and `blobs` entries.

When this closes: new fuzz targets cover `.blb` blob files and operator/write-set spill formats,
`manifest_decoder` seeds include populated index segments and blobs, a structure-aware SQL target
generates valid statement ASTs via `arbitrary` and executes them against an in-memory engine
checking for panics, bound violations, and differential results, and a scheduled sharded GitHub
Actions fuzzing workflow runs coverage-guided campaigns with corpus minimization, coverage
reporting, and committed regression seeds for any new crash.
