---
id: ISS-0070
title: "Settle reports settled while a frozen memtable is still unflushed"
status: done
closed: 2026-12-06
priority: P0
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

## Behavior

- The cause: `settle` counted a task as idle when its last step had found nothing to do
  and no step had done work since. A step that looked at its tree before a commit froze
  the memtable, and was noted after it, was such a step: the commit's wake was still
  queued, every task was "idle", and `settle` returned `true` over the frozen memtable
  (the task then ran and flushed it). The same window existed between two tasks: a step
  noted idle after another task's step made work for it.
- Now a step carries the work generation it began at (read before it looks for work), and
  the generation moves with every step that did work and with every wake for new work (a
  commit that froze a memtable, crossed the checkpoint volume or took the WAL spare, a
  checkpoint's or a build's installs, a rebuild request, a stalled committer). A task is
  idle for `settle` only if its last step found nothing and began at the current
  generation: after all the work made so far. `settle`'s own wakes of the tasks that have
  not looked do not move it.
- `settle` returning `true` therefore implies: every live task began a step after the last
  commit's wake and the last step that did work, and found nothing to do and no tree busy
  (so no frozen memtable is left). A settled engine with no new work stays settled, also
  for a zero timeout.

## Tests

- `rizzdb-txn` `settle::tests::a_step_that_began_before_new_work_is_not_idle`: an executor
  that never runs its tasks; the test notes the steps itself. Steps begin, commits freeze a
  memtable, the steps are noted as idle: `settle` is not settled (with the old bookkeeping
  it was: the test failed with "settled over a frozen memtable"). Steps that begin after
  the work and find nothing settle it, and it stays settled.
- `rizzdb-txn` `maintenance_driver::settle_runs_until_no_task_has_work` (the test that
  failed once in CI) and the rest of the suite unchanged.

## Outcome

- Delivered as specified: the cause is a defect of the API's bookkeeping (not of the
  test), shown by a deterministic test and fixed. No loom model was added: the window is
  between a step's look and its note, which the test drives directly.
- Gates: fmt, both clippy forms, check-disallowed, records check; the full checks run on ISS-0070 and ISS-0071 together: nextest 1639 passed, doc tests, the differentials in release, release clippy, rustdoc with all features, the column-primary run; the tiny-LSM run fails only `compact_table_rewrites_flushed_runs_into_larger_row_groups` (ISS-0080). Not run: loom, `check-bench-plain.py`, the per-crate checks, rustdoc without features.
