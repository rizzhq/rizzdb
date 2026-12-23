---
id: ISS-8c4b
title: "Improve check-closeout/watch-ci long-run ergonomics and add fast wait_index_ready visibility smoke"
status: planned
priority: P2
depends: []
created: 2026-12-23
---

# ISS-8c4b — Improve check-closeout/watch-ci long-run ergonomics and add fast wait_index_ready visibility smoke

## Goal

Add a fast-tier concurrency smoke test exercising `create_ordered_index` + `wait_index_ready` + immediate `begin_read_only()` visibility (`visible_ts >= ready_ts` and ready index visible in the snapshot) so `ISS-7rsz` regressions are caught in push `ci.yml` rather than waiting for `nightly.yml` TSAN, and improve `scripts/watch-ci.py` ergonomics with an explicit `--nightly-run <id>` / `--workflow nightly.yml` resume option (tested and linted via `scripts/check-scripts.py`) so watching >10m `nightly.yml` runs across the 600s hosted command cap is seamless.
