---
id: ISS-7rsz
title: "Ensure wait_index_ready waits for visible_ts >= ready_ts before returning"
status: done
priority: P1
milestone: MS-0044
depends: []
created: 2026-12-23
closed: 2026-12-23
---

# ISS-7rsz — Ensure wait_index_ready waits for visible_ts >= ready_ts before returning

## Goal

Fix a visibility race in `Engine::wait_index_ready` (`crates/rizzdb-txn/src/build.rs`) surfaced by `nightly.yml` `sanitizers-tsan` (`rizzdb-exec tests::index_extremes_keep_the_first_rows_of_the_order`):

`EngineInner::publish_ddl` swaps `self.catalog` (installing `Lifecycle::IndexReady(i)` at `ready_ts`) *before* advancing `self.commit.visible_ts` to `ready_ts` (`Release`) and bumping `self.lsm_env.progress`. `wait_index_ready` read `store.catalog.index_ready(latest_catalog_version, i)` and returned `Ok(ready_ts)` immediately without checking `self.visible_ts() >= ready_ts`. Under slow TSAN scheduling, a caller calling `engine.begin_read_only()` right after `wait_index_ready` could pin `read_ts < ready_ts`, observe the pre-ready catalog version, and fall back to a full scan instead of using the ready index.

## Outcome

- Updated `EngineInner::wait_index_ready` (`crates/rizzdb-txn/src/build.rs`) to sample `self.lsm_env.progress.generation()` before reading `catalog_snapshot()` / `visible_ts()` and to return `Ok(t1)` only once `self.visible_ts() >= t1` (waiting on the progress bump emitted after `visible_ts.store(ready_ts, Release)`).
- Verified with `rizzdb-exec` `tests::index_extremes_keep_the_first_rows_of_the_order`, full `scripts/check-closeout.py --pre-push`, and hosted `nightly.yml` (16/16 Linux jobs green including `sanitizers-tsan`).
