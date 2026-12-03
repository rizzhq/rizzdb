---
id: ISS-0042
title: "A column chunk checked in one pass at the cache insert: bulk reads by a bitmap and first reads after a start"
status: done
depends: [ISS-0040]
---

# ISS-0042 — A column chunk checked in one pass at the cache insert: bulk reads by a bitmap and first reads after a start

## Outcome

A column chunk entering the block cache from a point read is checked in one decode instead of
two, and a DICT Text chunk without building its values: the first read of many rows by a bitmap
633 → 128 ms locally, first sorted pages after a start about half.

## Specs

Phases [70](../archive/phases/phase-70-one-pass-chunk-check.md)
