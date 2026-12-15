---
id: ISS-7jy8
title: "Record the target architecture and re-plan the roadmap around it"
status: done
priority: P1
depends: []
created: 2026-12-15
adrs: [ADR-0077]
closed: 2026-12-15
---

# ISS-7jy8 — Record the target architecture and re-plan the roadmap around it

## Goal

Three milestones in a row closed with their zero-P0 audit criterion unmet or met only by
fixing after the audit, and the roadmap continued to add SQL surface on the same structure. An
independent assessment (2026-12-15, user-approved) concluded that the query layer and the derived
indexes need a new design while the storage core stays. When this issue closes, the target
architecture, the decision behind it, the P0 definition by threat model, the restructuring
milestones with their issues, and the reordered roadmap are in the repository.

## Outcome

Delivered as specified; records and documentation only, no code.

- `docs/target-architecture.md` and `ADR-0077`.
- `MS-0036` to `MS-0041` (planned) with goals, exit criteria, protocols and 31 issues;
  `ISS-z1aa` and `ISS-steg` moved to `MS-0037`.
- P0 definition and the audit's role updated in `docs/development-process.md` and
  `docs/issues/README.md`; roadmap reordered; `MS-0023`, `MS-0024`, `MS-0025`, `MS-0010`,
  `MS-0034`, `MS-0035` and the rest of `MS-0033` follow the restructuring.
- Gate: `scripts/records.py check`; local checks only.

