---
id: ISS-0043
title: "Format & memory caps"
status: planned
priority: P2
milestone: MS-0009
depends: [ISS-0039]
split-from: ISS-0039
created: 2026-12-03
---

# ISS-0043 — Format & memory caps

## Goal

- 64 MiB manifest snapshot limit, bitmap value-code reclamation/cap, per-row-group byte bound,
  conflict-table / index-root / key-log accounting under `memory_budget`, streaming WAL
  replay.
