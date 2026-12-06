---
id: ISS-0076
title: "A one-row commit right after large commits takes hundreds of ms"
status: done
priority: P2
milestone: MS-0008
depends: []
created: 2026-12-04
closed: 2026-12-06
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

## Outcome

Reproduced in release mode (`100` commits of `10 000` rows with a pinned read-only snapshot so
nothing is prunable, followed by a 1-row commit after every large commit and 5 final 1-row
commits, measuring `CommitBreakdown` and `LsmStats`):

- **Root cause named:** The 238–379 ms spike occurs **only** under `Maintenance::Manual`
  (no background executor) when a preceding 10 000-row commit freezes a memtable during
  `apply()` after passing `admit_storage()`, pushing `frozen == max_frozen (2)`. With no
  background thread to flush frozen memtables, the very next committer enters
  `Txn::prepare()` → `admit_storage()` → `Stall::Frozen` and synchronously runs `help()` to
  flush the frozen memtable (`SimVfs`: `total = 379.26 ms`, `prepare = 379.13 ms`,
  `section_wait = 2.6 µs`, `sequence = 26.2 µs`, `publish = 96.0 µs`, `own_sync = 2.3 µs`).
  It is **not** leftover publish, apply, or conflict-prune work; it is intentional LSM
  write-stall backpressure when background maintenance is explicitly turned off.
- **Default (`Maintenance::Background`) stays well within ADR-0019's 5 ms bound:**
  - `SimVfs` (zero disk sync), 1-row commit right after **every** one of 100 commits of 10 000
    rows: max **1.03 ms** across all 100 (`prepare = 9.7 µs`, `section_wait = 1.8 µs`,
    `sequence = 0.98 ms`, `publish = 14.1 µs`, `stalls = 0`, `over_100ms = 0`); unpinned 1-row
    commits: **11.8–38.9 µs**.
  - `StdVfs`, 5 single-row commits right after 100 × 10 000 rows: **2.8–6.4 ms** (of which
    2.3–5.8 ms is OS `fdatasync`; engine CPU `prepare + section_wait + sequence + publish` is
    **0.5–0.9 ms**, `stalls = 0`, `over_100ms = 0`).
  - `Reference` storage (`Maintenance::Manual`): max **266 µs** across all 100.
