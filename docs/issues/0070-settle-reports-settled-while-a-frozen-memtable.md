---
id: ISS-0070
title: "Settle reports settled while a frozen memtable is still unflushed"
status: planned
priority: P1
milestone: MS-0009
depends: []
created: 2026-12-04
---

# ISS-0070 — Settle reports settled while a frozen memtable is still unflushed

## Goal

`rizzdb::Db::settle` is public API and promises that no maintenance task has work left. In
CI run 46883883124 (commit `10fbd3b`) the fast-tier test `rizzdb-txn::maintenance_driver`
`settle_runs_until_no_task_has_work` failed once: `settle(WAIT)` returned `true` while
`lsm_status(t).frozen == 1` (flushes 32, compactions 24); 30 local reruns passed. Either
`settle` can report settled while a freeze is still being installed (a defect of the API), or
the test reads the status before a finished flush is visible (a defect of the test).

When the issue closes, the cause is named, a deterministic test (a hook in the freeze's
install window, or a loom model) shows it before the fix, and `settle` returning `true`
implies no frozen memtable and no task with work, or its documentation says what it promises.

From the suggestion box (2026-12-02).
