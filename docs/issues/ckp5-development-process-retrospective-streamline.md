---
id: ISS-ckp5
title: "Development process retrospective: streamline workflow, fix ADR friction, and prune low-value ceremony"
status: planned
priority: P1
milestone: MS-0018
depends: []
created: 2026-12-08
---

# ISS-ckp5 — Development process retrospective: streamline workflow, fix ADR friction, and prune low-value ceremony

## Goal

During the intensive sprint (`MS-0014`, `MS-0017`, and ~25 follow-up issues), several process
friction points showed up:
- **ADR gaps:** Significant format and architectural changes sometimes landed without an ADR and
  had to be backfilled later — we should diagnose *why* (unclear trigger, friction in the workflow,
  too many rules scattered across `AGENTS.md`, `docs/development-process.md`, and `.claude/skills/`,
  or lack of lightweight reminders).
- **Milestone / issue bookkeeping drift:** Work continued across ~25 ad-hoc issues while `MS-0017`
  remained `active` with 0 open issues and `MS-0014` remained `planned` with 11/11 `done`.
- **Ceremony & rule bloat:** Evaluate every rule, checklist item, skill, script, and closeout step
  in `AGENTS.md`, `docs/development-process.md`, `.claude/skills/`, `scripts/records.py`, and
  `tools/xtask` — identify what actually caught bugs or helped coordination vs. what only added
  friction and time without proportional value.

When this issue closes:
- A concise retrospective identifies concrete root causes (ADR misses, bookkeeping drift, slow
  loops, low-value ceremony) and proposes specific removals and simplifications for user approval.
- Approved updates are applied to `AGENTS.md`, `docs/development-process.md`, `.claude/skills/`,
  and `scripts/records.py` / `tools/xtask` — deleting rules, checks, or docs that no longer earn
  their keep and making the high-value ones (like timely ADRs and fast verification) effortless.

