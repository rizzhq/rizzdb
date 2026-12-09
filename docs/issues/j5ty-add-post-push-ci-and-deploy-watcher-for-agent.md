---
id: ISS-j5ty
title: "Add post-push CI and deploy watcher for agent sessions"
status: done
priority: P2
depends: []
created: 2026-12-09
closed: 2026-12-09
---

# ISS-j5ty — Add post-push CI and deploy watcher for agent sessions

## Goal

When an agent session pushes directly to `main`, push-triggered GitHub Actions workflows
(`CI`, `PG Drivers E2E`, `Records`, `Scripts`) and the downstream `workflow_run` workflow
(`Deploy demo`) finish several minutes later. Without a background watcher, failures (such as a
`Deploy demo` Docker build error after green `CI`) go unnoticed by the session that still holds
full context of the change.

Add a stdlib-only Python watcher (`scripts/watch-ci.py`) plus unit tests and an `AGENTS.md` rule
so every pushing session watches its commit's CI and downstream deploy in the background (zero
model-token polling while waiting) and automatically wakes up to investigate and fix failures.

## Outcome

- Added `scripts/watch-ci.py` to poll `gh run list --commit <sha>` for push-driven workflows
  (`push` and `workflow_run`), track the `CI` → `Deploy demo` handoff grace window, fail fast
  with failed job/step names and a bounded `--log-failed` tail (exit `1`), distinguish
  superseded/cancelled runs (exit `3`), retry transient `gh` errors, and support `--once` and
  `--wait-all`.
- Added unit tests in `scripts/tests/watch_ci_test.py` covering event filtering, deduplication,
  `CI` → `Deploy demo` handoff, fail-fast vs `--wait-all`, cancellation, retries, `--once`, and
  workflow-name alignment with `.github/workflows/ci.yml` and `.github/workflows/deploy-demo.yml`.
- Updated `AGENTS.md` to instruct Antigravity and Claude Code sessions to launch
  `scripts/watch-ci.py` in the background after every push to `main` and cap consecutive auto-fix
  retries at 2.
