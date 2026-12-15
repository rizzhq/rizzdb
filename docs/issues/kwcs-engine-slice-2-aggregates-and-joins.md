---
id: ISS-kwcs
title: "Engine slice 2: aggregates and joins"
status: in-progress
priority: P1
milestone: MS-0038
depends: [ISS-d0dh]
created: 2026-12-15
adrs: [ADR-0041, ADR-0079]
---

# ISS-kwcs — Engine slice 2: aggregates and joins

## Goal

Aggregate and join operators of the new engine (hash join, lookup join, grouped and ungrouped aggregates) with join ordering from row-count and distinct-value estimates. Gate as slice 1.
