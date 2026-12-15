---
id: ISS-pygb
title: "Prototype and ADR: push or pull pipelines for the operator tree"
status: done
priority: P1
milestone: MS-0036
depends: []
created: 2026-12-15
adrs: [ADR-0078]
closed: 2026-12-15
---

# ISS-pygb — Prototype and ADR: push or pull pipelines for the operator tree

## Goal

The operator interface must allow running a pipeline on several threads later without a second rewrite. Build a time-boxed prototype of a scan, filter, aggregate and hash join in both models over `Batch`, measure single-thread cost against the current operators on `rizzdb-sqlbench`, and record the choice in an ADR.

## Outcome

Physical execution is push pipelines of sources, stateless transforms and sinks (ADR-0078).

- **Prototype:** `experimental/rizzdb-pipeline-proto` runs scan, filter, hash aggregate and hash
  join in both models over the same kernels, checks every result against the engine's, and
  runs on the bench host as suite `ms36-pipeline`.
- **Measurement** (run `ms36-pipeline-1`, [iss-pygb-results.md](../experiments/iss-pygb-results.md)):
  push ÷ pull on one thread is 0.987–1.004 on 13 queries over a column and a row table. The push
  pipeline on 2 threads takes 0.53–0.65 of the one-thread time for scans, filters and small
  aggregates, with unchanged operators.
- **Against the current operators:** the prototype is 2.7–3.3× slower where the engine aggregates
  inside the column scan, and 1.1–1.7× faster on joins and the 100 000-group aggregate. The
  difference comes from kernels and scan pushdown, not from the model.
- **Deviations from the plan:**
  - The queries are the `scan` class of `scripts/bench/compare/compare.py` over tables loaded by
    `rizzdb-sqlbench`; the repository holds no other `rizzdb-sqlbench` query plan.
  - Of the four protocol suites only this one runs through the operators; `oltp-embedded`,
    `fts-probe` and `eshop-analytics` were not measured.
  - `docs/experiments/runs.tsv` gets the run's lines with ISS-jcnp: `manifest.py` refuses to
    write while the next bench VM is active.
