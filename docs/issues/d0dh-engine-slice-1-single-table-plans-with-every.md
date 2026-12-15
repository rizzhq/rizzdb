---
id: ISS-d0dh
title: "Engine slice 1: single-table plans with every access path, plan cache and streaming"
status: planned
priority: P1
milestone: MS-0038
depends: [ISS-zrk8, ISS-0brb]
created: 2026-12-15
---

# ISS-d0dh — Engine slice 1: single-table plans with every access path, plan cache and streaming

## Goal

First slice of the new engine: scan, filter, projection, sort, limit and distinct over one table, with primary-key point and range reads, ordered index, bitmap, full-text top-K and JSON path as scan alternatives chosen by the optimizer, a plan cache keyed by statement and catalog version, and results streamed from the root operator. Gate: no old-versus-new difference and the four benchmark suites within 10%.
