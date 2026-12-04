---
id: ISS-0045
title: "The demo's block cache share"
status: done
closed: 2026-12-04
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

## Outcome

Delivered as specified (the demo's configuration; the engine's default split unchanged).

- Locally (`demo-measure.py --target local --cpus 1`, the 1M image with banded prices), E3's
  readings after the other requests: at a 32 MiB cache laptops 2.24x and top cities 2.43x
  their warm time; at 48 MiB 2.23x and 1.73x; at 64 MiB 0.98x and 0.96x.
- Deployed (625f78e, the MS-0006 protocol, workflow run 47231529077): E3 met, every preset
  0.67-1.03x its warm time (laptops 52 ms after the other requests, 63 ms warm; top cities
  28 / 30 ms); E5 met with the larger cache: peak RSS 376 MiB (429 MiB in the run before, at
  a 32 MiB cache), 51 answered, 53 refused with the query-memory error, no restart.
- The general question of the issue (how a bulk read avoids evicting other requests' blocks)
  stays open: the demo's working set simply fits at 64 MiB.
