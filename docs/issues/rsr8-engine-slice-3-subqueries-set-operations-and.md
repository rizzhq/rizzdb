---
id: ISS-rsr8
title: "Engine slice 3: subqueries, set operations and CTEs"
status: in-progress
priority: P1
milestone: MS-0038
depends: [ISS-kwcs]
created: 2026-12-15
adrs: [ADR-0079]
---

# ISS-rsr8 — Engine slice 3: subqueries, set operations and CTEs

## Goal

Subqueries as dependent joins removed by decorrelation, set operations and CTEs as plan nodes of the new engine; no separate subquery executor remains. Gate as slice 1.
