---
id: ISS-0072
title: "Real-time tests in the fast tier fail on a loaded host"
status: planned
priority: P2
milestone: MS-0009
depends: []
created: 2026-12-04
---

# ISS-0072 — Real-time tests in the fast tier fail on a loaded host

## Goal

The fast tier (`--profile ci`) runs on every push, so a test that fails under load fails
pushes that changed nothing it covers. Seen:

- `rizzdb-log` `sim::tests::a_waiters_hold_excludes_its_wait`: a 200 ms hold must appear as a
  wait of at least 150 ms and the waiter's own hold stay below 50 ms; failed once when the
  run took 172 s instead of 105 s.
- `rizzdb-txn` `tests::wait_until_covered_times_out_on_sim_clock` hung 24 minutes once (30
  reruns pass in 0.03 s); probably the waiter reads its deadline from the sim clock after the
  one `clock.advance`, and nothing advances it again. The ci profile's `terminate-after` now
  ends such a run at 15 s, but the race stays.
- `rizzdb-txn::stress` `concurrent_transactions_match_the_model` failed once in the full
  workspace run under `RIZZDB_STORAGE=column` (2026-12-04, ISS-0091's close; 7.3 s where a
  passing run takes 5 s; the message was not kept). It passed 3 times alone and in 4 runs of
  the crate's suite afterwards. Its last assertions require that the threads interleaved
  (more than 1000 overlapping transactions, more than 100 conflicts within ten rounds),
  which depends on scheduling; a model mismatch would have failed inside a round, sooner.

- **Structural test-tier cleanup (`.config/nextest.toml`):** Retire the ~120-line hardcoded
  individual-test exclusion list in `[profile.ci]` by placing heavy/oracle/exhaustive tests into
  clean structural tiers (`tests/diff/`, `tests/slow/`, `mod slow`, or `slow_` prefix) so every
  test's CI cadence is obvious from its location and cannot drift silently.

When the issue closes, each such test either does not depend on wall time (a simulated clock,
an advance in a loop until the waiter finishes) or runs outside the parallel fast tier, the
200-run load rule passes for each, and `[profile.ci]` relies on structural tier filters instead
of a sprawling manual test-name allow/deny list.

From the suggestion box (2026-11-28, 2026-11-29) and the 2026-12-09 testing architecture audit.
