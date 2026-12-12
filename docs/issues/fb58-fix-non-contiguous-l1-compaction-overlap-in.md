---
id: ISS-fb58
title: "Fix non-contiguous L1 compaction overlap in compact_all and add L1 compaction invariants"
status: planned
priority: P1
milestone: MS-0028
depends: []
created: 2026-12-12
---

# ISS-fb58 — Fix non-contiguous L1 compaction overlap in compact_all and add L1 compaction invariants

## Goal

Finding 10 of the [2026-12-12-claude review](../reviews/2026-12-12-claude.md). Running `COMPACT`
on a healthy table after several small `CHECKPOINT`s and an `UPDATE` fails with
`XX000 checkpoint MANIFEST ... corrupted: level 1: runs not sorted by key or overlapping`, because
`compact_all` (`crates/rizzdb-txn/src/lsm/compact.rs`) selects a non-contiguous subset of level-1
runs and merges them into one output run that overlaps the skipped intermediate run.

Fix `compact_all` (and audit every compaction run-selection path in `lsm/compact.rs`) so level-≥1
compaction inputs are always contiguous key-range spans that preserve the non-overlapping invariant,
and add deterministic + randomized compaction-selection tests verifying manifest validity.
