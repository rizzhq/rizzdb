---
id: ISS-0045
title: "The demo's block cache share"
status: in-progress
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
- General case: how the engine divides a memory budget between the block cache and the rest by
  default, for any small instance whose working set exceeds the cache, and how a bulk read
  avoids evicting other requests' blocks. The demo's own cache size, if it is only right for
  the demo, is a change to its configuration, not to the default.

## Behavior

- The demo's memory budget is 128 MiB (was 64): its block cache, half the budget, is 64 MiB.
  Its configuration, not the engine's default (256 MiB, a 128 MiB cache), which is unchanged.
- Measured locally first (`scripts/demo-measure.py --target local --cpus 1 --only E3,E4`, the
  1M image with banded prices): E3's "after the other requests" readings at each cache size,
  then E5 on the deployed instance, since the cache's 32 MiB more count against its 512 MiB.

## Tests

- Configuration only: the demo's tests and the measurement (E3, E5).
