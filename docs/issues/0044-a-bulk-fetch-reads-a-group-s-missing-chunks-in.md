---
id: ISS-0044
title: "A bulk fetch reads a group's missing chunks in one file read"
status: done
depends: [ISS-0042]
---

# ISS-0044 — A bulk fetch reads a group's missing chunks in one file read

## Outcome

A bulk fetch by a bitmap reads a group's missing column chunks in one file read (at most 64 KiB)
instead of one read each: "Laptops by CPU/RAM" on the deployed demo first after a start 614 →
435 ms (9,903 → 3,301 reads), after other requests 382 → 231 ms.

## Specs

Phases [71](../archive/phases/phase-71-coalesced-chunk-reads.md)
