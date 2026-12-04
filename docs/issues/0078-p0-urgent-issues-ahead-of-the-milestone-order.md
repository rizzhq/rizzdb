---
id: ISS-0078
title: "P0: urgent issues ahead of the milestone order"
status: done
depends: []
created: 2026-12-04
closed: 2026-12-04
---

# ISS-0078 — P0: urgent issues ahead of the milestone order

## Goal

`issue next` picked only from the active milestone, so an urgent defect (ISS-0070's public
`settle`, ISS-0071's directory race) came early only if it was fitted into the active milestone,
whether it belonged there or not, and filing it in a later milestone deferred it.

When the issue closes, an urgent issue can be planned ahead of the milestone order without a
milestone of its own.

## Outcome

Delivered (2026-12-04), as the user chose: a fourth priority, `P0`.

- `scripts/records.py issue next`: the issue in progress, else a planned P0 issue of any
  milestone or none, else the active milestone's by priority; only one whose dependencies
  are done. `check` and `issue new` accept P0. Unit test: a P0 of no milestone and one of
  another milestone come before the active milestone's issues.
- `docs/issues/README.md` says what P0 is for: a data-safety, liveness or resource-bound
  defect, a public API defect, or a blocker of the work. An agent may set it and names it in
  the next close report, and the user may lower it. The same rule is in the milestones README,
  `development-process.md`, the `records` skill and `AGENTS.md`: deferring such a defect
  means filing it below P0, and that needs the user.
- Considered: P1 with no milestone as the urgent class. It needs no new level, but its
  meaning would depend on a missing field; the user chose P0.
- ISS-0070 and ISS-0071 are P0 with no milestone (out of MS-0006). `issue next` now gives
  ISS-0070.

Gate: `scripts/records.py check`, `scripts/tests/records_test.py`, `ruff`. Docs and scripts
only.
