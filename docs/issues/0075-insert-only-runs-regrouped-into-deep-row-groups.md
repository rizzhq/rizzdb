---
id: ISS-0075
title: "Insert-only runs regrouped into deep row groups when idle"
status: planned
priority: P2
milestone: MS-0010
depends: []
created: 2026-12-04
---

# ISS-0075 — Insert-only runs regrouped into deep row groups when idle

## Goal

An insert-only table with increasing keys is flushed into runs that trivial moves carry down
unchanged, so every level keeps a flush's small row groups and a column scan reads about 8x
more groups than the same data rewritten by compaction (ISS-0061 measured it; its fix,
`Database::compact_table`, needs the operator to call it).

When the issue closes, the engine regroups such runs into full-size row groups by itself when
idle, for every table with this write pattern. This needs a persisted mark of the bounds a
run was written with (`Origin` does not tell an intra-L0 merge's output).

From the suggestion box (2026-12-04).
