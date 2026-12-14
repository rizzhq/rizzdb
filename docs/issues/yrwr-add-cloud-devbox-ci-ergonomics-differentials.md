---
id: ISS-yrwr
title: "Add cloud-devbox CI ergonomics: --differentials build split and watch-ci nightly mode"
status: planned
priority: P2
milestone: MS-0031
depends: []
created: 2026-12-14
---

# ISS-yrwr — Add cloud-devbox CI ergonomics: --differentials build split and watch-ci nightly mode

## Goal

On 2-vCPU cloud devboxes with a 600s hosted non-daemon command cap, two closeout workflows
repeatedly hit timeouts and require manual workarounds:

1. `scripts/check-closeout.py --differentials` cold `[profile.differentials]` rebuilds after
   `rizzdb-core` edits exceed 600s; add `--build-only` and `--no-build` flags (or cached archive
   support) so build and execution can run in separate bounded steps.
2. Watching ~19-minute `nightly.yml` `workflow_dispatch` runs via `gh run watch` exceeds 600s and
   requires manual resume chunks; add a `--workflow nightly.yml` / `--run-id` watch mode to
   `scripts/watch-ci.py` with clean per-job status summaries.
