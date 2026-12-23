---
id: ISS-8c4b
title: "Improve check-closeout/watch-ci long-run ergonomics and add fast wait_index_ready visibility smoke"
status: done
priority: P2
depends: []
created: 2026-12-23
closed: 2026-12-23
---

# ISS-8c4b — Improve check-closeout/watch-ci long-run ergonomics and add fast wait_index_ready visibility smoke

## Goal

Add a fast-tier concurrency smoke test exercising `create_ordered_index` + `wait_index_ready` + immediate `begin_read_only()` visibility (`visible_ts >= ready_ts` and ready index visible in the snapshot) so `ISS-7rsz` regressions are caught in push `ci.yml` rather than waiting for `nightly.yml` TSAN, and improve `scripts/watch-ci.py` ergonomics with an explicit `--nightly-run <id>` / `--workflow nightly.yml` resume option (tested and linted via `scripts/check-scripts.py`) so watching >10m `nightly.yml` runs across the 600s hosted command cap is seamless.

## Outcome

- Added fast-tier concurrency smoke test [`wait_index_ready_guarantees_immediate_snapshot_visibility`](../../crates/rizzdb-txn/tests/fast/index_build.rs) exercising online ordered index builds under concurrent writers across all three row storages (`Reference`, `Lsm`, `Column`), asserting that `begin_read_only()` immediately after `wait_index_ready` observes `read_ts >= ready_ts` and reads cleanly and identically to a full table scan through the newly ready index (passes in ~0.20s in push `ci.yml`).
- Improved [`scripts/watch-ci.py`](../../scripts/watch-ci.py) long-run ergonomics: added `--nightly-run <id>` as a self-documenting alias for `--run-id <id>`, printed `resume: scripts/watch-ci.py --run-id <id>` when `watch_single_run` exits via `--once` or `--timeout` while the run is still active, and printed `watch: scripts/watch-ci.py --run-id <id>` in `check_nightly` when an active `nightly.yml` run for `HEAD` is in progress.
- Added unit test coverage in [`scripts/tests/watch_ci_test.py`](../../scripts/tests/watch_ci_test.py) and verified via `scripts/check-scripts.py` (all 70 Python files formatted/linted, `watch_ci_test.py` and full script suite passing).

