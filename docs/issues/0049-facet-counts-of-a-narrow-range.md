---
id: ISS-0049
title: "Facet counts of a narrow range"
status: planned
priority: P1
milestone: MS-0006
depends: [ISS-0035, ISS-0052]
split-from: ISS-0044
created: 2026-12-03
---

# ISS-0049 — Facet counts of a narrow range

## Goal

- The facet counts of a narrow price range within a category (2,391 rows) take 32 ms; profile
  the range conjunct's ordered read.
- General case: a selective range conjunct combined with an equality, in any table.
