---
id: ISS-zmzj
title: "Full-text recall: -ies stemming, non-Latin text unindexed, bm25 top-K under-fill inside a transaction"
status: planned
priority: P1
depends: []
split-from: ISS-w2e6
created: 2026-12-09
---

# ISS-zmzj — Full-text recall: -ies stemming, non-Latin text unindexed, bm25 top-K under-fill inside a transaction

## Goal

Full-text search misses documents a user expects ([the review](../reviews/2026-12-09-fable.md), finding B4; reproduced).

- `-ies → y`: "movies" is indexed as `movy`, so `movie` does not find it (also cookie, zombie).
- Explicit prefixes are stemmed before the prefix search (from the code).
- Every non-Latin letter is a separator: Cyrillic, Greek and CJK text is not indexed, silently.

When this closes: the stemmer's index and query forms agree for these classes (an independent
word-list oracle tests it), and non-Latin scripts are either tokenized or documented as
unsupported in the README.
