---
id: ISS-0077
title: "The index coverage wait parks instead of spinning"
status: done
priority: P2
milestone: MS-0024
depends: []
created: 2026-12-04
closed: 2026-12-24
---

# ISS-0077 — The index coverage wait parks instead of spinning

## Goal

With a background executor, `wait_until_covered` (`rizzdb-txn/src/maintenance.rs`) spins with
`yield_now` for its whole timeout while an index catches up: one core busy for the wait. A
parked wait, woken when coverage advances, costs nothing while waiting.

When the issue closes, the wait parks and is woken by the coverage change (with the timeout
kept), and a test shows it returns as soon as coverage is reached.

From the suggestion box (2026-11-29).

## Outcome

- Added `LiveSegmentIndex::wait_ready_timeout` (`crates/rizzdb-txn/src/seg_store/mod.rs`) which
  parks on `ready_cv` up to the caller's `timeout` (via `Clock::now`) and wakes immediately on
  `ready_cv.notify_all()` without spinning.
- Wired `timeout` and `&*self.config.clock` in `EngineInner::wait_for_index`
  (`crates/rizzdb-txn/src/maintenance.rs`).
- Added unit test `seg_store::wait_ready_tests::wait_ready_timeout_parks_and_wakes_immediately_on_notify`
  verifying both prompt timeout expiration and immediate condvar wakeup on snapshot publication.
- Verified with full `scripts/check-closeout.py --pre-push`.

