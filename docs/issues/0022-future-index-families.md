---
id: ISS-0022
title: "Future index families"
status: planned
priority: P3
depends: []
---

# ISS-0022 — Future index families

## Goal

- Post-v1 index families: geospatial indexes and advanced large-scale vector ANN variants beyond
  the core `VECTOR(N)` + hybrid search index shipped in `MS-0043`, all with exact MVCC visibility.
  (JSON indexing shipped in `MS-0019` via `JsonShredded` and `JsonBitmap`.)
