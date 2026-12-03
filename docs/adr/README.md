# Architecture Decision Records

One file per decision: `NNNN-short-slug.md`, numbered sequentially, created from
[`template.md`](template.md). See [the development process](../development-process.md) for when
to write one.

Statuses: `Proposed` → `Accepted` → (`Superseded by NNNN` | `Deprecated`). The body of an accepted
ADR is never rewritten. A reversed decision gets a new ADR and the old one is marked superseded.
Anything smaller, including a cut, is a dated entry in the ADR's `Amendments` section with a note
in its header and in the index below, made in the same commit as the change
([process](../development-process.md#adr-lifecycle)).

**Audit of 2026-11-26:** all 40 ADRs were checked against the code and later ADRs (P2 decision log
row 72). Three are current as written (0021, 0028, 0036), two were already superseded (0001, 0007)
and 35 got an `Amendments (ADR audit, 2026-11-26)` section. "Superseded in part" below means a
decision of the ADR was replaced or cut while the rest stands. Two ADRs differ from the code with
no later decision behind the difference: 0009 (validity bitmap, Arrow conversion) and 0011 (a
seeded deterministic executor).

**Lint tooling (2026-11-30, decision log row 136):** where an ADR says a rule is enforced by
`scripts/check-disallowed.sh`, `scripts/check_foundation_names.py` or
`scripts/check_index_gates.py`, the rule is now part of `cargo xtask check-disallowed`
(`tools/xtask`), which reads Rust tokens instead of lines. The rules are unchanged except that
test code is recognised by its `cfg` at any depth and code inside a macro's input is checked.

## Index

| # | Title | Status |
| --- | --- | --- |
| [0001](0001-in-memory-authoritative-row-store.md) | In-memory authoritative row store for P0 | Superseded by 0013 |
| [0002](0002-logical-only-wal.md) | Logical-only WAL with checksummed commit records | Accepted; amended by 0018, 0022, 0023, 0027, 0036; amended in Phase 29a (another format is `UnsupportedFormat`) |
| [0003](0003-single-commit-sequencer.md) | Single commit sequencer and contiguous publication | Accepted; amended by 0016, 0023 |
| [0004](0004-timestamps-and-identifiers.md) | Timestamps and identifiers | Accepted; amended by 0018, 0025 |
| [0005](0005-snapshot-isolation-first-committer-wins.md) | Snapshot isolation with first-committer-wins | Accepted; amended by 0017, 0025, 0029, 0035 |
| [0006](0006-snapshot-registry-and-gc-horizon.md) | Snapshot registry and GC horizon | Accepted; superseded in part by 0017; amended by 0016, 0035 |
| [0007](0007-column-segments-with-delta-merge.md) | Column segments at T0 with delta merge by RowId | Superseded by 0035 |
| [0008](0008-bitmap-index-candidate-superset.md) | Bitmap index as candidate superset with recheck | Accepted; amended by 0016, 0022, 0030, 0031, 0033, 0035 |
| [0009](0009-own-batch-type-arrow-later.md) | Own lightweight batch type; Arrow and DataFusion later | Accepted; amended by 0021, 0026; validity and Arrow conversion differ from the code |
| [0010](0010-p0-data-types.md) | Data types for P0 | Accepted; amended by 0025, 0026 |
| [0011](0011-deterministic-io-and-simulation.md) | Deterministic I/O seam and simulation testing | Accepted; amended by 0018, 0038; no seeded deterministic executor exists |
| [0012](0012-catalog-ddl-and-manifest.md) | Catalog durability, DDL and the manifest | Accepted; superseded in part by 0036; amended by 0018, 0020, 0022, 0029, 0030, 0035, 0038; amended in Phase 29a (another format is `UnsupportedFormat`) |
| [0013](0013-authority-interface-and-table-storage.md) | Authority interface and per-table storage | Accepted; superseded in part by 0024; amended by 0025 |
| [0014](0014-lsm-row-store.md) | LSM tree for the row-primary store | Accepted; amended by 0025, 0029, 0034, 0036, 0037 |
| [0015](0015-column-primary-tables.md) | Column-primary tables | Accepted (Phase 15; rewritten before acceptance); amended by 0024, 0034 |
| [0016](0016-synchronous-maintenance-and-non-blocking-reads.md) | Synchronous maintenance of cheap representations and non-blocking reads | Accepted (Phase 11); amended by 0023, 0024, 0029, 0030, 0035, 0041 (Phase 29c: the framework in `rizzdb-index`) |
| [0017](0017-conflict-table-and-two-horizons.md) | Recent-change table for conflicts, and two horizons | Accepted (table part, Phase 8; horizons and pin policy, Phase 10); amended by 0023, 0025, 0029, 0037 |
| [0018](0018-wal-v2-manifest-v2-and-io.md) | WAL format 2, manifest v2 and storage I/O | Accepted; superseded in part by 0023, 0036; amended by 0029, 0035, 0038; amended in Phase 29a (one format check) |
| [0019](0019-lock-hold-invariant.md) | Lock-hold invariant | Accepted (Phase 10); amended by 0034, 0035, 0041 (Phase 29c: the lock classes and the commit-section flag in `rizzdb-base`) |
| [0020](0020-stable-column-ids-and-schema-evolution.md) | Stable column identifiers and schema evolution | Accepted (identity part Phase 8, DDL part Phase 16); amended by 0025, 0027, 0030, 0035 |
| [0021](0021-columnar-query-results.md) | Columnar query results | Accepted |
| [0022](0022-persisted-representations.md) | Persisted secondary representations | Accepted (Phase 14); superseded in part by 0035; amended by 0033, 0041 (Phase 29c: the index file, the checkpoint decisions and the loading in `rizzdb-index`) |
| [0023](0023-group-commit-and-watermarks.md) | Group commit, three watermarks and an ordered publish stage | Accepted (Phase 20); amended by 0024, 0035, 0039 |
| [0024](0024-narrow-table-storage-traits.md) | Narrow table-storage traits; commits apply only to the tables they touch | Accepted (Phase 21); amended by 0025, 0029, 0030, 0035; amended in Phase 29a (`TableStorage`, `LsmProbe` retired) and Phase 29b (visibility replaces the probe lint); amended by 0041 (Phase 29c: `RowSource`; the keep-set types and `IndexDelta` in `rizzdb-index`) |
| [0025](0025-encoded-keys-and-composite-primary-keys.md) | Encoded keys, composite primary keys and a `RowId` without a partition | Accepted (Phase 22); amended by 0029; amended in Phase 29a (another format is `UnsupportedFormat`) |
| [0026](0026-decimal-date-timestamp-and-one-type-dispatch.md) | Decimal, date and timestamp types, and one type-dispatch point | Accepted (Phase 22); amended by 0029, 0033, 0035 |
| [0027](0027-partial-column-update-records.md) | Partial-column update records | Accepted (Phase 22); amended by 0029, 0031, 0033, 0035 |
| [0028](0028-counting-allocator-for-rizzdb-memory.md) | A counting allocator for `rizzdb-memory` | Accepted (Phase 22) |
| [0029](0029-ordered-secondary-indexes-as-table-trees.md) | Ordered secondary indexes as trees of the table | Accepted (Phase 23); amended in Phase 29a (another format is `UnsupportedFormat`); amended by 0041 (Phase 29c: the ordered core in `rizzdb-index`) |
| [0030](0030-online-index-build-and-representation-drops.md) | Online index build, and dropping indexes and projections | Accepted (Phase 23); superseded in part by 0035; amended by 0041 (Phase 29c) |
| [0031](0031-bitmap-dirty-only-on-change.md) | Bitmap indexes: a row becomes dirty only when its indexed value changes | Accepted (Phase 24); amended by 0033, 0041 (Phase 29c: the writer in `rizzdb-index`) |
| [0032](0032-filtered-facet-counts-and-bitmap-selection.md) | Filtered facet counts and bitmap selection in the planner | Accepted (Phase 24); amended by 0033, 0035, 0041 (Phase 29c: the facet algebra in `rizzdb-index`); the column fraction is 0.35; amended in Phase 66 (range conjuncts from ordered indexes) |
| [0033](0033-multi-column-bitmap-indexes-and-bands.md) | Bitmap indexes over several columns, and numeric bands | Accepted (Phase 24b); amended by 0035, 0036; amended in Phase 29a (another format is `UnsupportedFormat`) |
| [0034](0034-column-run-format-v2-and-no-merge-scan.md) | Column run format 2: row groups, typed encodings and a scan that merges only overlaps | Accepted (Phase 25a); amended: RLE and the DICT filter cut, a FOR filter added |
| [0035](0035-resident-projections-retired.md) | Resident column projections retired: column-primary tables and secondary indexes instead | Accepted (Phase 25b); amended in Phase 29a (another format is `UnsupportedFormat`); amended in Phase 29b (`rizzdb-column` is `rizzdb_lsm::memtable`); amended by 0041 (Phase 29c) |
| [0036](0036-manifest-edit-log.md) | The manifest as an edit log | Accepted (Phase 26a); amended in Phase 29a (a manifest of format 1–7 or above 8 is `UnsupportedFormat`, never a fallback; byte 0 keeps the CRC-first rule) |
| [0037](0037-change-driven-storage-policy.md) | A storage policy driven by change volume | Accepted (Phase 26a); amended by its implementation notes |
| [0038](0038-vfs-directory-lock-and-export.md) | A directory lock and a link-or-copy export in the `Vfs` | Accepted (Phase 26a/26b); superseded in part: the hard-link export was cut; amended in Phase 29a (export vestiges removed); amended in Phase 30a (`create` removes only its own leftovers) |
| [0039](0039-owned-sessions-and-engine-close.md) | Owned sessions and the engine's close | Accepted (Phase 26b); superseded in part: `Session::read_at`, `Session::sync` and `sealed` were cut |
| [0040](0040-online-backup.md) | Online backup: a held manifest, exported immutable files and a sealed WAL tail | Accepted (Phase 26b); amended: the export always copies; amended in Phase 29a (`BackupOptions.mode`, `linked_bytes` removed); amended in Phase 30a (a failed cleanup may leave a complete backup) |
| [0041](0041-foundation-crate-and-index-crate.md) | A foundation crate below the engine, and indexes in their own crate | Accepted (Phase 29c; implemented by its items 1–7: `rizzdb-base` and `rizzdb-index`) |
| [0042](0042-maintenance-driver.md) | The engine drives its own maintenance | Accepted (Phase 30b; implementation pending) |
| [0043](0043-bounded-open-run-files.md) | A bound on open run files | Accepted (Phase 65) |

## Reviews

Review logs for ADRs that are not covered by a phase spec are archived in [`archive/adr-reviews/`](../archive/adr-reviews/):

- [2026-10-31: agent review of ADR 0001–0011](../archive/adr-reviews/2026-10-31-agent-review-0001-0011.md)
- [2026-10-31: agent review of ADR 0001–0012, round 2](../archive/adr-reviews/2026-10-31-agent-review-0001-0012-round2.md)
- [2026-11-02: agent review of ADR 0013–0021](../archive/adr-reviews/2026-11-02-agent-review-0013-0021.md)
