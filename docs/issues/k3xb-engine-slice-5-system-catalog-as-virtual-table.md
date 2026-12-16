---
id: ISS-k3xb
title: "Engine slice 5: system catalog as virtual table scans"
status: in-progress
priority: P2
milestone: MS-0038
depends: [ISS-d0dh]
created: 2026-12-15
adrs: [ADR-0079]
---

# ISS-k3xb — Engine slice 5: system catalog as virtual table scans

## Goal

`pg_catalog` and `information_schema` as scan sources of the new engine instead of an AST rewrite with its own materialization. Gate as slice 1, plus the driver and ORM suites.
