---
id: ISS-fs8r
title: "Unify test tier filters, replace manual differentials regex, and deduplicate CI workflows"
status: planned
priority: P1
milestone: MS-0030
depends: []
created: 2026-12-13
---

# ISS-fs8r — Unify test tier filters, replace manual differentials regex, and deduplicate CI workflows

## Goal

Test tiers and CI workflows have accumulated evolutionary sprawl:

- `.config/nextest.toml` maintains a 25-line hand-written regex list of specific test names in
  `[profile.differentials]` (with legacy phase/batch comments) that silently drifts whenever new
  differential tests are added.
- `.github/workflows/` duplicates work across 9 workflows (e.g., `pg-drivers.yml` runs on push and
  is duplicated inside `nightly.yml`), and legacy comments referencing old decision-log rows remain
  in `ci.yml` and `.config/nextest.toml`.
- Several standalone top-level integration binaries and mixed-tier modules blur the boundary
  between `fast`, `suite`, `diff`, and `slow`.

Replace `[profile.differentials]` with a clean structural filter over `tests/diff/` (re-homing any
misplaced differential tests), deduplicate overlapping CI workflows, remove stale historical
comments from active workflow/config files, and document the clean tier boundaries in
`docs/testing.md`.
