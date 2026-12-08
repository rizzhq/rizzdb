---
id: ISS-bkrf
title: "Execute approved dependency reductions, deduplications, and workspace manifest cleanup"
status: planned
priority: P2
milestone: MS-0018
depends: [ISS-4kap]
created: 2026-12-08
---

# ISS-bkrf — Execute approved dependency reductions, deduplications, and workspace manifest cleanup

## Goal

Execute the user-approved changes from the direct and transitive dependency audit (`ISS-4kap`),
improving clean/incremental compile time, reducing `target/` and binary disk footprint, and
cleaning up workspace manifest inconsistencies (`[workspace.dependencies]` centralization, crate
version alignment `0.0.0` vs `0.1.0`, feature trimming, duplicate crate elimination such as
`syn`/`rand`/`getrandom`/`crc32c` vs `crc-fast`, and any approved minimal extractions or in-house
replacements, plus `web/` dependency cleanup).

When this issue closes:
- All user-approved dependency changes from `docs/reviews/dependency-audit-2026-12.md` are merged
  with full test, differential, loom, and frontend verification.
- Exact before/after measurements on the same clean `CARGO_TARGET_DIR` protocol are recorded in
  `## Outcome`: external package count, duplicate version count, clean debug/release/test build
  times, `target/` disk footprint, and release binary sizes.
- Any significant stack or replacement decision is recorded in a concise ADR.

