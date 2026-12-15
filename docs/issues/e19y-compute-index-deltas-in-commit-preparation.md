---
id: ISS-e19y
title: "Compute index deltas in commit preparation"
status: planned
priority: P1
milestone: MS-0039
depends: []
created: 2026-12-15
---

# ISS-e19y — Compute index deltas in commit preparation

## Goal

Publishing a commit tokenizes text and flattens JSON for every changed document under the global commit lock. Move the computation of all index deltas to the prepare step so publish only installs them; write throughput on a table with a full-text index must not fall with document length.
