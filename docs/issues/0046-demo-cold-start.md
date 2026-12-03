---
id: ISS-0046
title: "Demo cold start"
status: planned
priority: P1
milestone: MS-0006
depends: [ISS-0052]
split-from: ISS-0044
created: 2026-12-03
---

# ISS-0046 — Demo cold start

## Goal

- The database opens in 4–5 s, once in 40 starts in 16.6 s (cause unknown; not changed by
  Phases 67–69).
- General case: the open time of any database of this size (manifest, indexes, statistics),
  and its variance on a slow disk; not a shortcut for the demo's data.
