---
id: ISS-0076
title: "A one-row commit right after large commits takes hundreds of ms"
status: planned
priority: P2
milestone: MS-0008
depends: []
created: 2026-12-04
---

# ISS-0076 — A one-row commit right after large commits takes hundreds of ms

## Goal

A reviewer's probe (`prune_probe.rs`, Phase 30a) showed a one-row commit taking 238–285 ms
in release right after 100 commits of 10 000 rows, before any GC (nothing prunable). It is
not the prune; possibly publish or apply work left by the large commits landing on the next
commit. ADR-0019 states a 5 ms single-row p99.

When the issue closes, the case is reproduced on the current engine (or shown gone), the cost
is named, and a single-row commit after large ones stays within ADR-0019's bound, or the ADR
is amended with the reason.

From the suggestion box (2026-11-27).
