---
id: ISS-pygb
title: "Prototype and ADR: push or pull pipelines for the operator tree"
status: in-progress
priority: P1
milestone: MS-0036
depends: []
created: 2026-12-15
---

# ISS-pygb — Prototype and ADR: push or pull pipelines for the operator tree

## Goal

The operator interface must allow running a pipeline on several threads later without a second rewrite. Build a time-boxed prototype of a scan, filter, aggregate and hash join in both models over `Batch`, measure single-thread cost against the current operators on `rizzdb-sqlbench`, and record the choice in an ADR.
