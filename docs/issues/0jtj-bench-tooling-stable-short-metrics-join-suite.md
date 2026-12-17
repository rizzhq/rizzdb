---
id: ISS-0jtj
title: "Bench tooling: stable short metrics, join suite, host profiler, safer startup"
status: planned
priority: P2
depends: []
created: 2026-12-17
---

# ISS-0jtj — Bench tooling: stable short metrics, join suite, host profiler, safer startup

## Goal

Benchmark gates on sub-millisecond metrics could not settle a 10% bar:

- engine-ab's own old-versus-old half moved `pure_bitmap_facets` by 23%, `fts_update_docs` by
  up to 37% and the DML metrics by 16%. `fts_update_docs` times only 50 updates (about 1.5 ms)
  right after the OLTP suite.
- The profile suite ran `oltp/2d` at a different scale from the gate.
- The bench host has no profiler, and callgrind on devboxes is undocumented.
- Under valgrind, facets fall back to scans because background maintenance lags.

Also missing:

- No suite joins tables.
- DML regressions surfaced only on the bench host: no local A/B step exists.
- `gce_startup.py` runs real VM setup (`mkfs`, instance delete) outside a VM without a dry-run
  flag.
- Suite fixtures have no recorder.
- The gateway's `partial` status (final) is undocumented.
- The daily launch limit (12, raised to 16) blocked a closing run.

When this closes, every engine-ab metric has a noise floor below 10% or is judged against its A/A
half, a join suite and a profiler path exist, and the startup script refuses to run outside a VM.
