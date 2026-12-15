---
id: ISS-49xd
title: "Spill to disk in sort, aggregate, distinct and hash join"
status: planned
priority: P1
milestone: MS-0041
depends: [ISS-gb38]
created: 2026-12-15
---

# ISS-49xd — Spill to disk in sort, aggregate, distinct and hash join

## Goal

Blocking operators fail at the memory budget. Implement spill behind the memory-reservation interface so a query larger than its budget completes.
