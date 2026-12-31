# ADR-0035 — Resident column projections retired: column-primary tables and secondary indexes instead

- **Status:** accepted
- **Created:** 2026-11-19
- **Supersedes:** [ADR-0007](0007-column-segments-with-delta-merge.md), [ADR-0022](0022-persisted-representations.md)
- **Amends:** [ADR-0005](0005-snapshot-isolation-first-committer-wins.md), [ADR-0006](0006-snapshot-registry-and-gc-horizon.md), [ADR-0008](0008-bitmap-index-candidate-superset.md), [ADR-0012](0012-catalog-ddl-and-manifest.md), [ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md), [ADR-0018](0018-wal-v2-manifest-v2-and-io.md), [ADR-0019](0019-lock-hold-invariant.md), [ADR-0020](0020-stable-column-ids-and-schema-evolution.md), [ADR-0023](0023-group-commit-and-watermarks.md), [ADR-0024](0024-narrow-table-storage-traits.md), [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md), [ADR-0027](0027-partial-column-update-records.md), [ADR-0030](0030-online-index-build-and-representation-drops.md), [ADR-0032](0032-filtered-facet-counts-and-bitmap-selection.md), [ADR-0033](0033-multi-column-bitmap-indexes-and-bands.md)
- **Amended by:** [ADR-0036](0036-manifest-edit-log.md), [ADR-0041](0041-foundation-crate-and-index-crate.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)
- **Related:** [ADR-0015](0015-column-primary-tables.md), [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0034](0034-column-run-format-v2-and-no-merge-scan.md)

## Context

A projection ([ADR-0007](0007-column-segments-with-delta-merge.md), persisted by [ADR-0022](0022-persisted-representations.md)) is a resident column copy of some columns of a
row-primary table. It consists of an in-memory segment at `T0` and the synchronous delta log of
newer versions ([ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md)). Compactions and rewrites swap generations, and every checkpoint
writes the whole segment again (`<id>.seg`). The P2 architecture review (P4) found two column
stacks with two encodings, two zone-map implementations and two scan paths. It found 145 bytes
of memory per row, and whole-segment rewrites at checkpoints that cause the 58 × write
amplification at 100 commits/s (P2 exit criterion 6).

The user's decision D4 (`docs/p2-plan.md`, "Decisions") reads: "**D4 — resident
projections:** retired if the an earlier revision and an earlier revision measurements support it."

- **the earlier part.** Its workloads were the e-shop, the analytics comparison, `commit-disk`,
  `latency` and `lsm-reads`. None of them reads a projection: the analytics comparison reads a
  column-primary table, and the e-shop creates no projection.
- **The one measured use** is the earlier `facet-sel` table "row with a projection" (reported,
  not gated). There a bitmap scan fetches rows from the projection, not from the row store.
- **the earlier part** is the earlier measurement (its spec, exit 5). It runs the column-primary
  table on the same sweep with column run format 2 ([ADR-0034](0034-column-run-format-v2-and-no-merge-scan.md)), next to the projection table.

The LSM memtable is the delta log over an empty segment ([ADR-0014](0014-lsm-row-store.md) amendment 2). It must stay.

## Decision

0. **Precondition (D4).** This decision takes effect only if the earlier post measurement
   supports it. In the medians of `p25-post-1.3`, the column-primary table's forced bitmap
   lookup p50 must be at most 3 × the row-with-projection table's forced bitmap lookup p50 at
   the 0.1 %, 1 % and 3 % points of `facet-sel`. If the condition is missed, an earlier revision does not
   start, and the retirement goes back to the user with the figures. The ADR then stays
   `Proposed`.
1. **Projections are removed from the engine.** That covers `create_projection` and
   `drop_projection`, `ProjectionDef` and `ProjectionId`, the catalog changes `CreateProjection`
   and `DropProjection`, the projection writer and its generation swaps (compaction, rewrite),
   persistence (`.seg` files, `FileKind::Segment`, the manifest's projection key), recovery's
   loaded segments, the planner's `Scan::Column` and `AccessPath::Column`, the bitmap scan's
   "fetch from a covering projection" source, and the projection statistics and accessors.
2. **The replacement is the table's storage plus secondary indexes.** A table that needs
   columnar scans is created column-primary ([ADR-0015](0015-column-primary-tables.md), with [ADR-0034](0034-column-run-format-v2-and-no-merge-scan.md)'s format). A table that needs
   ordered or selective access gets ordered ([ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md)) or bitmap ([ADR-0031](0031-bitmap-dirty-only-on-change.md)–[ADR-0033](0033-multi-column-bitmap-indexes-and-bands.md)) indexes. Choosing
   a table's storage at creation stays the only way to get a column layout. Converting a table's
   storage is not provided ([ADR-0014](0014-lsm-row-store.md) amendment 10 deferred it; it stays deferred).
3. **What stays in `rizzdb-column`:** the chunked delta log and its writer, roots, runs, arenas and
   `RowSet` (the memtable of every LSM table), the `SetOnce` cell, and the P0 delta store as the
   delta log's test oracle. The segment shrinks to the schema the log needs (column types). Segment
   blocks, their encodings and zone maps, `SegmentBuilder`, the merge-on-read with segment rows,
   generation builds and segment files are deleted. After this, run format 2 ([ADR-0034](0034-column-run-format-v2-and-no-merge-scan.md)) is the
   one at-rest column encoding, written by both the memtable flush and compaction.
4. **What stays in the maintenance framework:** the synchronous apply step, its failure semantics
   and the lifecycle handover ([ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md)) remain for bitmap indexes, which are their only
   synchronous representation from now on. Generation swaps ([ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md) amendment 3) are deleted
   with their only user.
5. **Format.** The catalog changes `CreateProjection` (tag 1) and `DropProjection` (tag 7) and the
   manifest's projection key are no longer valid. The spec's format generation (Part B) bumps the
   manifest and the record payload format (the WAL segment layout does not change, so its
   format number stays), so that a database that could
   hold a projection is refused at open with `Unsupported`, and nothing is deleted (D2: no
   migration). A `.seg` file name is no longer recognized as an id-named file, so no process
   deletes or reads one.
6. **The planner.** With no projections, the bitmap scan's fetch source is the table's store.
   The selectivity fractions keep their keys, row store 0.7 and column-primary store, minus the projection case of [ADR-0032](0032-filtered-facet-counts-and-bitmap-selection.md) decision 5.

## Alternatives considered

- **Keep projections and persist them incrementally**. That
  would mean a second column store with its own compaction, its own checkpoint rules and its own
  format next to [ADR-0034](0034-column-run-format-v2-and-no-merge-scan.md)'s runs. This is the problem P4 names.
- **Re-implement projections as a second LSM row tree in format 2** (a covering column copy kept
  by the table's LSM). That is possible later as a covering index ([ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md) excluded covering
  columns). No P2 workload needs it, and decision 0 makes the retirement depend on
  column-primary tables meeting the facet-sel evidence.
- **Keep the code and stop creating projections.** It would leave the dead weight in every
  recovery path, the crash loop and the differentials, and keep the two encodings P4 names.

## Consequences

- One column stack: run format 2 for data at rest, the delta log in memory. The e-shop and the
  analytics workload are unchanged.
- The model differentials and the crash loop lose the projection access path. Snapshot
  equivalence (README invariant 1) is still checked across row, column-primary, bitmap and
  ordered-index access paths on three storages.
- A row-primary table can no longer get a column copy. A user who wants both fast point updates
  and fast scans of a table chooses column-primary (writes cost a row-tree put per change in
  either storage), or waits for a covering index in P3.
- Checkpoints no longer rewrite segment files. That removes the cause of P1's write-amplification
  figure that the architecture review names. the earlier change-driven checkpoints remain the rest
  of P2 exit criterion 6.
- On acceptance: [ADR-0007](0007-column-segments-with-delta-merge.md) becomes `Superseded by ADR-0035`. [ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md) gets an amendment note
  (generation swaps deleted; synchronous representations are bitmap indexes). [ADR-0022](0022-persisted-representations.md) gets one
  (the projection component is deleted; the index component stays). [ADR-0030](0030-online-index-build-and-representation-drops.md) gets one
  (`drop_projection` is deleted with the kind). [ADR-0032](0032-filtered-facet-counts-and-bitmap-selection.md) gets one (decision 5: no projection
  fetch source).

## Amendments

### 2026-11-26

Changes from the initial decision:

- Decision 0's precondition was missed on runs `p25-post-1/2` and met on `p25-post-5` after the user-chosen change A10c, not on the medians of `p25-post-1.3` (P2 decision log rows 33(a), 34(c)).
- Decision 6's "the earlier value" is 0.35.
- This ADR amends [ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md), [ADR-0022](0022-persisted-representations.md), [ADR-0030](0030-online-index-build-and-representation-drops.md) and [ADR-0032](0032-filtered-facet-counts-and-bitmap-selection.md) and supersedes [ADR-0007](0007-column-segments-with-delta-merge.md); those now say so in their headers.

### 2026-11-26

Decision 5's "refused at open with `Unsupported`" no longer holds: a manifest or record payload
of an older format is refused with `Error::UnsupportedFormat { file, kind, found, expected }`,
and nothing is deleted ([ADR-0036](0036-manifest-edit-log.md), [ADR-0018](0018-wal-v2-manifest-v2-and-io.md)).

### 2026-11-26

Decision 3's "What stays in `rizzdb-column`" now reads "what stays in `rizzdb_lsm::memtable`": the
crate `rizzdb-column` is folded into `rizzdb-lsm` as the module `memtable`
(`crates/rizzdb-lsm/src/memtable/`), unchanged. The delta log, its writer, roots, runs, arenas, `RowSet` and `SetOnce` are there; the P0 delta
store, the delta log's test oracle (`memtable::oracle`, the gated `mod delta`), is compiled only
with `rizzdb-lsm`'s `testing` feature, which `rizzdb-txn`'s `testing` enables.

### 2026-11-28

Decision 4's framework, which kept its writers as trait objects that never named a
representation type, now names the bitmap index writer in one place: a provided,
`#[doc(hidden)]` method `SyncWriter::index_writer` (`None` for every other writer) replaces the
downcast `as_any_mut`, for the prune install step and the engine's gated test support ([ADR-0041](0041-foundation-crate-and-index-crate.md) decision 3). Bitmap indexes stay
the framework's only synchronous representation; the framework and the index writer move
together to `rizzdb-index` ([ADR-0041](0041-foundation-crate-and-index-crate.md)), so the trait naming the writer creates no dependency
between crates.

### 2026-11-29 — [ADR-0041](0041-foundation-crate-and-index-crate.md)

In the commit that moves it: decision 4's framework and the bitmap
index writer it names (`SyncWriter::index_writer`) are both in `rizzdb-index`
(`rizzdb_index::sync_rep`, `rizzdb_index::writer`), as the amendment of 2026-11-28 expected.

### 2026-12-15 — [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)

Retires `SyncReps` bitmap maintenance and reintroduces `<id:020>.seg` files as `FileKind::IndexSegment` for derived indexes.
