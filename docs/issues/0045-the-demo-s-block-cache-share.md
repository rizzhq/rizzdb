---
id: ISS-0045
title: "The demo's block cache share"
status: planned
priority: P1
milestone: MS-0006
depends: [ISS-0044, ISS-0052]
split-from: ISS-0044
created: 2026-12-03
---

# ISS-0045 — The demo's block cache share

## Goal

- The demo's block cache (16 MiB) does not hold a bulk read's chunks beside the other
  requests' ("Laptops by CPU/RAM" after other requests: 6,496 of 9,903 chunks missed,
  231 ms against 125–152 ms repeated); decide its share of the memory budget.
