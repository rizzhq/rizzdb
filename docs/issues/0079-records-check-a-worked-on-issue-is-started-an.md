---
id: ISS-0079
title: "Records check: a worked-on issue is started, an open issue's goal is written"
status: done
depends: []
created: 2026-12-04
closed: 2026-12-04
---

# ISS-0079 — Records check: a worked-on issue is started, an open issue's goal is written

## Goal

ISS-0068 had four commits on `main` (`f932483` to `165de47`, measurement-job probes) while
its file still said `status: planned` and its `## Goal` was still `issue new`'s placeholder.
It was filed at ISS-0067's close with the placeholder, and its session began with probes in
`scripts/bench/` without setting the status. A second session's `issue next` would have
offered it as free, and a new P0 (ISS-0078) put another issue ahead of it. ISS-0061 and
ISS-0064 also never showed `in-progress`, but each was filed and done in one commit, which
leaves no window. Six other issues of 2026-12-04 followed the rule. Nothing checked it: the
process asks for the status "with the first work", and a probe is easily not counted as work.

When the issue closes, a commit on a planned issue and an open issue with no goal fail the
check that runs before every push and in CI.

## Outcome

Delivered (2026-12-04):

- `scripts/records.py issue start ISS-NNNN` sets a planned issue `in-progress` and names any
  other issue in progress (another session's?).
- `records.py check` now also fails when:
  - an open issue's `## Goal` still holds the placeholder (`check_open_goals`);
  - a commit of `origin/main..HEAD` (HEAD alone in CI's shallow checkout) ends its subject
    with a planned issue's id (`check_commits`).
- Unit tests for both checks and for `start`.
- Process step 1 and the `records` skill say to start the issue with the first commit,
  probes and measurements included, and why: the status is the only sign between sessions.
- ISS-0068 was set `in-progress`. Its goal was written from ISS-0067's outcome, and its
  session was told.

Gate: `scripts/records.py check`, `scripts/tests/records_test.py`, `ruff`.
