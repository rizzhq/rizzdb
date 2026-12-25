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
status: active             # planned | active | in-review | done | dropped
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
data. Name only the benchmark suites the milestone's change runs through; a prototype of one
component names the workloads it is measured on, not every standing suite.

## Scope

What belongs to the milestone and what does not.

## References

Engines and files in `refs/` (`docs/project/references.md`) studied at activation to shape the
design and exit criteria (or `n/a` for purely process/ops milestones).

## Outcome

Written at close: each criterion with its measured figure and verdict, what was cut, the
issues done.

## Retrospective

Written at close (3–6 lines): what worked well, what caused friction and lessons learned,
what process/DX improvements were made or deferred, and whether to proceed to a feature
milestone or schedule hygiene/cooldown work.
```

Rules (`scripts/records.py check`):

- **At most one milestone is `active` or `in-review`**: the live milestone the work or closeout
  review is on. Both `active` and `in-review` milestones require `## Exit criteria`,
  `## Protocol`, and `## References`; a `planned` milestone keeps only its high-level `## Goal`
  and rough direction / `## Scope`.
- **Planned milestones stay high-level (issues optional)**: do not pre-split a full list of
  detailed `IS-XXXX` issues for a `planned` milestone before it is activated, because detailed
  specs go stale as the engine evolves. Attaching individual `IS-XXXX` issues to a `planned`
  milestone is optional (for concrete follow-ups or known defects that clearly belong there). Full
  issue decomposition, `## Exit criteria`, `## Protocol`, and `## References` are written and
  verified against the current codebase at milestone activation.
- **The next issue** is the one in progress, else a P0 issue (of any milestone or none), else
  the highest priority (then oldest created, then lowest id) planned issue of the `active`
  milestone; only one whose dependencies are done: `scripts/records.py issue next`. While a
  milestone is `in-review`, `issue next` stops pulling planned milestone work (only in-progress
  issues and P0s remain actionable).
- **Review and closeout wait for the user**: once all milestone issues are `done`, the coordinator
  moves the milestone to `in-review` (`scripts/records.py milestone review MS-NNNN`), runs the
  closeout gate / measures exit criteria by the protocol, writes `## Outcome` and
  `## Retrospective`, and triages open suggestions; the user signs off and closes it
  (`scripts/records.py milestone close MS-NNNN`). The next milestone is activated and started in a
  fresh session.

MS-0001 to MS-0005 are the fixed milestone plans P0–P4 of before 2026-12-03; their plans and
decision logs are in [archive/](../archive/). `milestone new` checks `origin/main` before
allocating the next sequential `MS-NNNN`.
