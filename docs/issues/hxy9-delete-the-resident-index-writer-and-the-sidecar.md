---
id: ISS-hxy9
title: "Delete the resident index writer and the sidecar lifecycle"
status: planned
priority: P1
milestone: MS-0040
depends: [ISS-kbja, ISS-wwe3]
created: 2026-12-15
---

# ISS-hxy9 — Delete the resident index writer and the sidecar lifecycle

## Goal

Once all three index families are segments, delete the resident bitmap writer, the whole-snapshot `.idx` persistence, the sidecar state machine and the rebuild-when-stale path. Recovery after an unclean shutdown performs no full index rebuild.
