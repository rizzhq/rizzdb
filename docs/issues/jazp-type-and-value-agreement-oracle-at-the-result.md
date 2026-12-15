---
id: ISS-jazp
title: "Type and value agreement oracle at the result boundary"
status: planned
priority: P1
milestone: MS-0037
depends: []
created: 2026-12-15
---

# ISS-jazp — Type and value agreement oracle at the result boundary

## Goal

A statement's declared column type and the values it returns can disagree (decimal scale, `COALESCE`/`CASE` branches, portals after DDL), and nothing checks it mechanically. Add a check, active in every differential, SLT and fuzz run, that each value leaving a statement has the type its description declared, and fix or file what it finds in the current engine.
