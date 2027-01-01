# ADR-0083 — Derived indexes are manifest-registered segments with signed deltas

- **Status:** accepted
- **Created:** 2026-12-15
- **Amends:** [ADR-0008](0008-bitmap-index-candidate-superset.md)
- **Related:** [ADR-0002](0002-logical-only-wal.md), [ADR-0003](0003-single-commit-sequencer.md), [ADR-0017](0017-conflict-table-and-two-horizons.md), [ADR-0019](0019-lock-hold-invariant.md), [ADR-0023](0023-group-commit-and-watermarks.md), [ADR-0035](0035-resident-projections-retired.md), [ADR-0036](0036-manifest-edit-log.md), [ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md), [ADR-0106](0106-unified-bounded-filepool-shared-across-run-and.md), [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md), [ADR-0116](0116-zerocopy-binary-layouts-and-panic-free-trust.md)

## Context

Bitmap, JSON path, and full-text indexes share one lifecycle of an in-memory delta and
immutable segments, and leaves one question to a prototype: a separate segment per index, or
an index section inside each data run. Today the bitmap index is fully resident, persisted as
one whole-snapshot file registered in the manifest ([Indexes & Derived Segments](../internals/indexes-and-segments.md)), with a per-row latest-value
table in the writer; full-text and JSON indexes are sidecar files outside the manifest that
are rebuilt after an unclean shutdown.

A segmented-bitmap prototype reading e-shop and `fts-probe` facet queries across 1 to 64
immutable pieces checked every answer against the resident index. Bench-host medians
(200 000 rows):

- One piece reads like the resident index (`fts-probe` facets: 66 vs 66–68 µs).
- Pieces that only list the rows they wrote, so that readers mask older pieces, cost per
  piece whatever their size: two pieces 1.2–3.8× of one, sixteen 2.4–18×, sixty-four 4–52×.
  This is all an index inside data runs can offer, and its piece count is the run count of
  the row tree (4 to 12 level-0 runs plus one per level).
- Deltas that name the rows that lost each value cost by their content: one delta holding 1 %
  of the rows costs 1.06–1.09× of one piece, one holding 25 % costs 1.14–1.33×.
- Merging pieces costs 0.1–34 ms; building one from 200 000 rows costs 20–80 ms, and an in-run
  index is built from rows at every compaction of its run.

## Decision

**Separate segments.** A derived index is a set of its own immutable segment files registered
in the manifest. No index data is stored in data runs; the run format does not change.

**Common lifecycle** (bitmap and facet, JSON path, full-text):

- An in-memory delta with a fixed byte cap receives prepared changes at publish.
- Flushing the delta writes a segment covering a commit-timestamp range. It is live once a
  synced manifest edit ([ADR-0036](0036-manifest-edit-log.md)) references it; the edit names the index, the range and the
  segments it replaces.
- Merging runs in maintenance beside compaction, by the index's own policy, independent of
  the row tree's shape.
- Recovery loads the segments the manifest names and replays the WAL above the newest
  segment's range into the delta. Nothing is rebuilt by a table scan.
- Backup, drop and retirement treat segments as they treat run files ([Storage & WAL](../internals/storage-and-wal.md)).
- Segment blocks are read through the shared block cache; decoded bitmaps of hot values are
  cached, since decoding per query costs 1.6–2.9×.

**Bitmap segments.** One *base* segment holds value to row bitmap for every row up to its
timestamp. A *delta* segment and the in-memory delta hold, per value, the rows that gained it
and the rows that lost it. The lost value comes from the row's old image in commit
preparation, so the writer keeps no per-row latest-value table and segments keep no
written-row masks. A row whose value did not change is in neither set.

**Merge policy.** At most one base and a bounded number of delta segments per index (first
bound: 4). Deltas merge among themselves; when they hold more than a fixed share of the
base's rows (first value: 2 %), they merge into a new base.

**Snapshots.** The rule of [ADR-0008](0008-bitmap-index-candidate-superset.md) stays: the index answers exactly for rows outside the
dirty set and rechecks dirty rows against the row version at the reader's snapshot. The
dirty set covers changes above the version horizon and lives in the delta and in each
segment's footer; a merge drops rows settled below the horizon.

## Alternatives considered

- **Index section inside each data run:** readers must mask across every run (2.4–52× at 16–64
  pieces), a run cannot name lost values without reading older runs, the index is rebuilt
  from rows at every compaction, and the run format changes for every index family.
- **Segments with written-row masks instead of signed deltas:** no need for the old image, but
  even a 1 % second piece costs 1.2–1.6×.
- **Keep the resident whole-snapshot file:** memory proportional to the index and a full
  rewrite per persist; the reason to move derived indexes to immutable segments.

## Consequences

- Segmented derived indexes depend on transaction-prepared index deltas for the old image.
- Its facet criterion (within 10 % of the baseline) holds in the prototype only while deltas
  hold about 1 % of the rows (1.06–1.09×). The merge thresholds above are set for that and must
  be measured again with the real delta and snapshot recheck, which the prototype lacks.
- JSON path segments use the bitmap format keyed by path and value. Full-text segments use the
  same lifecycle; each family defines its own binary segment codec.
- The prototype's e-shop evaluator is 3.5× slower than the engine's on one piece. That is the
  evaluator, not the format, so the engine must keep its fast evaluator when moving it
  onto segments.
