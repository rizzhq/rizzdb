# Milestones

A milestone is one goal for one area, between the [roadmap](../roadmap.md) (the direction, a
page) and an [issue](../issues/README.md) (one deliverable). One file per milestone:
`NNNN-<slug>.md`, referred to as `MS-NNNN` everywhere, created with
`scripts/records.py milestone new`. Issues name their milestone in their front matter
(`milestone: MS-0006`).

```markdown
---
id: MS-0006
title: "The demo on Cloud Run is fast and robust"
status: active             # planned | active | done | dropped
created: 2026-12-03
closed: 2027-01-10         # once done or dropped
---

# MS-0006 — The demo on Cloud Run is fast and robust

## Goal

Why this milestone, and what will be true at its end.

## Exit criteria

Measurable criteria, each with its target and its baseline. Set before the work, approved by
the user; changing or dropping one is the user's decision.

## Protocol

How each criterion is measured: host, data, repetitions, which figure counts. Fixed before the
data.

## Scope

What belongs to the milestone and what does not.

## Outcome

Written at close: each criterion with its measured figure and verdict, what was cut, the
issues done.

## Retrospective

Written at close (3–6 lines): what worked well, what caused friction and lessons learned,
what process/DX improvements were made or deferred, and whether to proceed to a feature
milestone or schedule hygiene/cooldown work.
```

Rules (`scripts/records.py check`):

- **At most one milestone is `active`**: the one the work is on. An active milestone has
  `## Exit criteria` and `## Protocol`; a planned one may have only its `## Goal`.
- **The next issue** is the one in progress, else a P0 issue (of any milestone or none), else
  the highest priority (then oldest created, then lowest id) planned issue of the active milestone;
  only one whose dependencies are done: `scripts/records.py issue next`.
- **Closing a milestone waits for the user**: the coordinator measures the criteria by the
  protocol, writes `## Outcome` and `## Retrospective` (including suggestion triage and whether
  to go straight to the next feature milestone or schedule hygiene/cooldown work); the user
  closes it and makes another one active.

MS-0001 to MS-0005 are the fixed milestone plans P0–P4 of before 2026-12-03; their plans and
decision logs are in [archive/](../archive/). `milestone new` checks `origin/main` before
allocating the next sequential `MS-NNNN`.
