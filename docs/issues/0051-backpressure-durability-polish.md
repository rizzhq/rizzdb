---
id: ISS-0051
title: "Backpressure & durability polish"
status: planned
priority: P2
milestone: MS-0009
depends: [ISS-0039, ISS-0043]
split-from: ISS-0043
created: 2026-12-03
---

# ISS-0051 — Backpressure & durability polish

## Goal

- Slowdown stage before `WriteStalled`, durable failure state for failed ordered-index builds,
  long-snapshot GC/dirty-set handling.
