---
id: ISS-gb38
title: "One memory manager with fixed shares"
status: planned
priority: P1
milestone: MS-0041
depends: []
created: 2026-12-15
---

# ISS-gb38 — One memory manager with fixed shares

## Goal

Resident structures that exceed their share shrink the block cache and write buffer, and the run-metadata budget is reported but not enforced. Introduce one memory manager with fixed shares for block cache, write buffers, index deltas and the query pool, with back-pressure or an error at a share's cap.
