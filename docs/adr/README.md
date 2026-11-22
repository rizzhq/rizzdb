# Architecture Decision Records

One file per decision: `NNNN-short-slug.md`, numbered sequentially, created from
[`template.md`](template.md). See [the development process](../development-process.md) for when
to write one.

Statuses: `Proposed` → `Accepted` → (`Superseded by NNNN` | `Deprecated`). An accepted ADR is
never rewritten. To change a decision, write a new ADR and mark the old one as superseded.

## Index

| # | Title | Status |
| --- | --- | --- |
| [0001](0001-in-memory-authoritative-row-store.md) | In-memory authoritative row store for P0 | Superseded by 0013 |
| [0002](0002-logical-only-wal.md) | Logical-only WAL with checksummed commit records | Accepted |
| [0003](0003-single-commit-sequencer.md) | Single commit sequencer and contiguous publication | Accepted |
| [0004](0004-timestamps-and-identifiers.md) | Timestamps and identifiers | Accepted |
| [0005](0005-snapshot-isolation-first-committer-wins.md) | Snapshot isolation with first-committer-wins | Accepted |
| [0006](0006-snapshot-registry-and-gc-horizon.md) | Snapshot registry and GC horizon | Accepted |
| [0007](0007-column-segments-with-delta-merge.md) | Column segments at T0 with delta merge by RowId | Superseded by 0035 |
| [0008](0008-bitmap-index-candidate-superset.md) | Bitmap index as candidate superset with recheck | Accepted |
| [0009](0009-own-batch-type-arrow-later.md) | Own lightweight batch type; Arrow and DataFusion later | Accepted |
| [0010](0010-p0-data-types.md) | Data types for P0 | Accepted |
| [0011](0011-deterministic-io-and-simulation.md) | Deterministic I/O seam and simulation testing | Accepted |
| [0012](0012-catalog-ddl-and-manifest.md) | Catalog durability, DDL and the manifest | Accepted |
| [0013](0013-authority-interface-and-table-storage.md) | Authority interface and per-table storage | Accepted |
| [0014](0014-lsm-row-store.md) | LSM tree for the row-primary store | Accepted |
| [0015](0015-column-primary-tables.md) | Column-primary tables | Accepted (Phase 15; rewritten before acceptance) |
| [0016](0016-synchronous-maintenance-and-non-blocking-reads.md) | Synchronous maintenance of cheap representations and non-blocking reads | Accepted (Phase 11) |
| [0017](0017-conflict-table-and-two-horizons.md) | Recent-change table for conflicts, and two horizons | Accepted (table part, Phase 8; horizons and pin policy, Phase 10) |
| [0018](0018-wal-v2-manifest-v2-and-io.md) | WAL format 2, manifest v2 and storage I/O | Accepted |
| [0019](0019-lock-hold-invariant.md) | Lock-hold invariant | Accepted (Phase 10) |
| [0020](0020-stable-column-ids-and-schema-evolution.md) | Stable column identifiers and schema evolution | Accepted (identity part Phase 8, DDL part Phase 16) |
| [0021](0021-columnar-query-results.md) | Columnar query results | Accepted |
| [0022](0022-persisted-representations.md) | Persisted secondary representations | Accepted (Phase 14) |
| [0023](0023-group-commit-and-watermarks.md) | Group commit, three watermarks and an ordered publish stage | Accepted (Phase 20) |
| [0024](0024-narrow-table-storage-traits.md) | Narrow table-storage traits; commits apply only to the tables they touch | Accepted (Phase 21) |
| [0025](0025-encoded-keys-and-composite-primary-keys.md) | Encoded keys, composite primary keys and a `RowId` without a partition | Accepted (Phase 22) |
| [0026](0026-decimal-date-timestamp-and-one-type-dispatch.md) | Decimal, date and timestamp types, and one type-dispatch point | Accepted (Phase 22) |
| [0027](0027-partial-column-update-records.md) | Partial-column update records | Accepted (Phase 22) |
| [0028](0028-counting-allocator-for-nexdb-memory.md) | A counting allocator for `nexdb-memory` | Accepted (Phase 22) |
| [0029](0029-ordered-secondary-indexes-as-table-trees.md) | Ordered secondary indexes as trees of the table | Accepted (Phase 23) |
| [0030](0030-online-index-build-and-representation-drops.md) | Online index build, and dropping indexes and projections | Accepted (Phase 23) |
| [0031](0031-bitmap-dirty-only-on-change.md) | Bitmap indexes: a row becomes dirty only when its indexed value changes | Accepted (Phase 24) |
| [0032](0032-filtered-facet-counts-and-bitmap-selection.md) | Filtered facet counts and bitmap selection in the planner | Accepted (Phase 24) |
| [0033](0033-multi-column-bitmap-indexes-and-bands.md) | Bitmap indexes over several columns, and numeric bands | Accepted (Phase 24b) |
| [0034](0034-column-run-format-v2-and-no-merge-scan.md) | Column run format 2: row groups, typed encodings and a scan that merges only overlaps | Accepted (Phase 25a) |
| [0035](0035-resident-projections-retired.md) | Resident column projections retired: column-primary tables and secondary indexes instead | Accepted (Phase 25b) |
| [0036](0036-manifest-edit-log.md) | The manifest as an edit log | Accepted (Phase 26a) |
| [0037](0037-change-driven-storage-policy.md) | A storage policy driven by change volume | Accepted (Phase 26a) |
| [0038](0038-vfs-directory-lock-and-export.md) | A directory lock and a link-or-copy export in the `Vfs` | Proposed (Phase 26a/26b) |
| [0039](0039-owned-sessions-and-engine-close.md) | Owned sessions and the engine's close | Accepted (Phase 26b) |
| [0040](0040-online-backup.md) | Online backup: a held manifest, exported immutable files and a sealed WAL tail | Accepted (Phase 26b) |

## Reviews

Review logs for ADRs that are not covered by a phase spec live in [`reviews/`](reviews/):

- [2026-10-31: agent review of ADR 0001–0011](reviews/2026-10-31-agent-review-0001-0011.md)
- [2026-10-31: agent review of ADR 0001–0012, round 2](reviews/2026-10-31-agent-review-0001-0012-round2.md)
- [2026-11-02: agent review of ADR 0013–0021](reviews/2026-11-02-agent-review-0013-0021.md)
