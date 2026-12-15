---
id: ISS-b98m
title: "Engine slice 4: INSERT, UPDATE and DELETE as plan nodes"
status: in-progress
priority: P1
milestone: MS-0038
depends: [ISS-d0dh]
created: 2026-12-15
adrs: [ADR-0079]
---

# ISS-b98m — Engine slice 4: INSERT, UPDATE and DELETE as plan nodes

## Goal

DML as plan nodes over a child plan in the new engine, with `RETURNING` as a projection and `ON CONFLICT`, defaults, checks and foreign keys enforced in the node. Gate as slice 1.
