---
id: ISS-0124
title: "The comparison's durable commits are measured on a disk with a real sync"
status: planned
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0095
created: 2026-12-05
---

# ISS-0124 — The comparison's durable commits are measured on a disk with a real sync

## Goal

- ISS-0095's write class measures a statement and its commit, each engine with a synced
  log. On the development session's disk a sync takes 0.01 ms or 2 to 4 ms depending on
  the file's state, not on the engine, so the single-row rows of the table (insert, update
  and delete by key) say nothing about the engines. The Cloud Run job's file system is
  memory: it cannot measure writes at all.
- When closed: the write and mixed classes run on the bench VM's disk
  (`docs/bench-gcp.md`), the report states the disk's own sync time beside the figures
  (a file of the log's size, appended and synced), and the comparison document has the
  single-row commits and the group commit (several writers) from there.
