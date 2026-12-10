---
id: ISS-0072
title: "Real-time tests in the fast tier fail on a loaded host"
status: done
priority: P1
milestone: MS-0009
depends: []
created: 2026-12-04
closed: 2026-12-10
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

## Behavior

1. **Deterministic timing for fast-tier wait/hold and concurrency tests:**
   - `rizzdb-log` `sim::tests::a_waiters_hold_excludes_its_wait` drives `SimVfs` hold/wait
     accounting through a `#[cfg(test)]` simulated clock and pre-lock ask signal instead of
     `std::thread::sleep(200 ms)` and wall-clock `< 50 ms` assertions.
   - `rizzdb-txn` `tests::wait_until_covered_times_out_on_sim_clock` synchronizes with the spawned
     waiter before advancing `SimClock` and advances `SimClock` on each poll tick rather than
     stalling 5,000 ms before a second advance.
   - `rizzdb-txn::diff` `stress::concurrent_transactions_match_the_model` skips full-round
     aggregate interleaving thresholds when `RIZZDB_SEED` or `RIZZDB_SEED_CAP` caps seeds per
     round, and allows up to 30 rounds (exiting as soon as `overlapping > 1_000 && conflicts > 100`)
     so heavy host scheduling serialization does not cause false failures.
2. **Structural `[profile.ci]` tier filtering (`.config/nextest.toml`):**
   - Replace all `114` hardcoded `test(=...)` exclusions and per-module `::diff` regexes in
     `[profile.ci]` with pure structural tier rules:
     `not (package(rizzdb-bench) | binary_id(/::(diff|slow)$/) | test(/(^|::)slow_/) | test(/::slow::/))`.
   - Prefix or wrap the 90 non-`diff` heavy/exhaustive tests with `slow_` or `mod slow` (keeping
     `[profile.differentials]` selectors in sync and adding zero new Cargo link units).
3. **Sub-second fast-tier test hygiene:**
   - Right-size oversized fixtures and split multi-feature end-to-end tests exceeding the `1.0 s`
     `[profile.ci]` budget (`otel_monitoring`, `admin_lifecycle`, `bulk_load`,
     `task_and_helper_steps_continue_one_flush_and_one_compaction`,
     `commits_proceed_during_a_held_backfill`,
     `an_index_built_over_rows_of_two_shapes_holds_the_added_columns_default`,
     `without_an_executor_stalled_committers_help`,
     `aggregates_over_streamed_joins_match_brute_force`) without dropping any invariant or storage
     mode.

## Tests

- `0` `test(=...)` lines in `[profile.ci]` of `.config/nextest.toml`; `scripts/check-closeout.py --differentials` and `scripts/check-scripts.py` remain green.
- `200/200` consecutive runs of `a_waiters_hold_excludes_its_wait` and
  `wait_until_covered_times_out_on_sim_clock` (plus stressed runs of
  `concurrent_transactions_match_the_model` including `RIZZDB_STORAGE=column` and
  `RIZZDB_SEED_CAP=1`) under parallel CPU load on the 2-vCPU host.
- `3` consecutive warm runs of `scripts/check-closeout.py --pre-push` completing in `≤ 75 s`
  median with `0` tests `>= 1.0 s` in `target/nextest/ci/junit.xml`.

## Outcome

Delivered as specified:

- **Deterministic timing & concurrency resilience:**
  - `rizzdb-log` `sim::tests::a_waiters_hold_excludes_its_wait` now uses a `#[cfg(test)]`
    simulated hold clock (`HoldInstant::Sim`) and pre-lock ask handshake on `SimVfs`, asserting
    exact `200 ms` wait and `1 ms` hold with zero wall-clock sleeps (`0.011 s`).
  - `rizzdb-txn` `tests::wait_until_covered_times_out_on_sim_clock` synchronizes with the spawned
    waiter before polling and advances `SimClock` on each `1 ms` poll tick rather than stalling
    `5 s` before a second advance (`0.013 s`).
  - `rizzdb-txn::diff` `stress::concurrent_transactions_match_the_model` skips full-round
    aggregate interleaving thresholds when `RIZZDB_SEED` or `RIZZDB_SEED_CAP` caps seeds below a
    200-seed round, and allows up to 30 rounds (exiting as soon as thresholds are met).
  - Passed `200/200` consecutive runs of both fast-tier tests plus `3/3` `RIZZDB_STORAGE=column`
    and `RIZZDB_SEED_CAP=1` runs of `concurrent_transactions_match_the_model` under 4-thread
    parallel CPU load on the 2-vCPU host.
- **Structural `[profile.ci]` tier filtering (`.config/nextest.toml`):**
  - Replaced all `114` hardcoded `test(=...)` exclusions and per-module `::diff` regexes in
    `[profile.ci]` with 4 structural rules (`package(rizzdb-bench)`, `binary_id(/::(diff|slow)$/)`,
    `test(/(^|::)slow_/)`, `test(/::slow::/)`), prefixing/wrapping the 90 non-`diff` heavy tests
    with `slow_` / `mod slow`, keeping `[profile.differentials]` in sync, and adding zero new link
    units.
  - Added `threads-required = 2` override for multi-threaded `rizzdb-demo-shop::suite` server
    tests, batched `ensure_product_events_seed` via `Database::insert_rows`, switched non-reopen
    `otel_monitoring` / `otel_backend` tests to `in_memory_with`, and right-sized/split oversized
    fast-tier suites.
- **Measured `--pre-push` & JUnit timings (2-vCPU Linux devbox + `mold`):**
  - Warm `scripts/check-closeout.py --pre-push`: **`60.3 s` median** (`59.9 s`, `60.3 s`, `61.9 s`
    across 3 clean warm runs, down from `~104 s` at `MS-0019` closeout and `68.3 s` pre-change
    `mold` baseline; target `≤ 75 s`).
  - `[profile.ci]` JUnit budget: **`0` tests `>= 1.0 s`** (down from `12`) and **`92.0 s` total
    CPU-slot** across `1,334` tests (down from `117.9 s`, well below the `110 s` soft cap).
- **Verification gate:** Local `scripts/check-closeout.py --fast`, `scripts/check-scripts.py`,
  `200/200` CPU-loaded test loop, and hosted `ci.yml` push gate.


