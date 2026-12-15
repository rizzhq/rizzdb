---
id: ISS-kjhz
title: "Bitmap and facet indexes as segments"
status: planned
priority: P1
milestone: MS-0040
depends: [ISS-11ja]
created: 2026-12-15
---

# ISS-kjhz — Bitmap and facet indexes as segments

## Goal

Implement the index-segment ADR for bitmap and facet indexes: bounded in-memory delta, manifest-registered immutable segments read through the block cache, merging in maintenance, WAL replay of the delta only, and no per-row latest-value table. Gate: index-versus-scan oracle and facet benchmarks within 10%.
