---
id: ISS-yrwr
title: "Add cloud-devbox CI ergonomics: --differentials build split and watch-ci nightly mode"
status: done
priority: P2
milestone: MS-0031
depends: []
created: 2026-12-14
closed: 2026-12-19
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

## Outcome

Delivered as specified (local gates: `scripts/check-scripts.py` green across all 26 test modules +
`ruff` + `shellcheck`, live `scripts/watch-ci.py --workflow nightly.yml --once` verified against
run `50465659357`, and `scripts/check-closeout.py --pre-push`):

- `scripts/check-closeout.py`: added `--build-only` and `--no-build` flags for `--differentials`
  backed by `cargo nextest archive` / `--archive-file` (`target/differentials-tests.tar.zst` by
  default, overridable via `--archive-file`), rejecting them when `--differentials` is not set.
- `scripts/watch-ci.py`: added `--workflow <name>` (`--branch`, optional commit SHA filter) and
  `--run-id <id>` modes (`watch_single_run`), with `format_jobs_table` printing per-job
  `[PASS]`/`[SKIP]`/`[WARN]`/`[FAIL]`/`[WAIT]` status, durations, failed steps, and failed log
  tails (treating pre-start no-runner cancellations like `macos-smoke` as warnings).
- Added unit tests in `scripts/tests/check_closeout_test.py` and `scripts/tests/watch_ci_test.py`,
  and documented both workflows in `docs/testing.md`.

