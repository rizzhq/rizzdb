---
id: ISS-wwe3
title: "Full-text index as segments with 64-bit row identity"
status: planned
priority: P1
milestone: MS-0040
depends: [ISS-kjhz]
created: 2026-12-15
---

# ISS-wwe3 — Full-text index as segments with 64-bit row identity

## Goal

Move the full-text index to segments (term dictionary, postings, document lengths, deleted bitmap) with BM25 statistics summed over segments and 64-bit row identity; remove the 1 GiB file cap and the silent table-scan fallback. Gate: `fts-probe` within 10% and relevance parity unchanged.
