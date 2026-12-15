---
id: ISS-eb22
title: "Evictable Bloom filters and block indexes"
status: planned
priority: P1
milestone: MS-0041
depends: [ISS-gb38]
created: 2026-12-15
---

# ISS-eb22 — Evictable Bloom filters and block indexes

## Goal

Each open run pins its Bloom filter, block index and group directory, so resident memory grows linearly with data. Read run metadata through the cache so it can be evicted.
