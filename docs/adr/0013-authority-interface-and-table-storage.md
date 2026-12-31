# ADR-0013 — Authority interface and per-table storage

- **Status:** accepted
- **Created:** 2026-11-02
- **Superseded in part by:** [ADR-0024](0024-narrow-table-storage-traits.md)
- **Amended by:** [ADR-0025](0025-encoded-keys-and-composite-primary-keys.md)
- **Audit (2026-11-26):** Superseded in part by [ADR-0024](0024-narrow-table-storage-traits.md); amended by [ADR-0025](0025-encoded-keys-and-composite-primary-keys.md). The body below is the decision as accepted; what no longer
  holds is listed in [Amendments (ADR audit, 2026-11-26)](#amendments-adr-audit-2026-11-26).
- **Related:** supersedes [ADR-0001](0001-in-memory-authoritative-row-store.md); [ADR-0002](0002-logical-only-wal.md), [ADR-0005](0005-snapshot-isolation-first-committer-wins.md), [ADR-0012](0012-catalog-ddl-and-manifest.md); README invariants 1, 3, 4, 5

## Context

[ADR-0001](0001-in-memory-authoritative-row-store.md) made an in-memory row map the only authoritative representation for P0. P1 needs data
larger than memory and, by the P0 review (decision 6), column-primary tables. Commit
validation, representation builds, checkpoints, recovery and the query fallback all name the
P0 row store directly (RFC 0001, review question 6).

## Decision

- Every table has exactly one **authority**, chosen at `CREATE TABLE` with
  `storage = 'row' | 'columnar'` (default `row`). One partition per table in P1.
- The authority implements one trait (RFC 0001 section 8.1): coverage `[lower,
  applied_through]` with `lower` never above the version horizon (ADR-0017); `key_owner(ts,
  key)` for uniqueness checks outside the commit section; `next_sequence`; an infallible
  synchronous `apply` of commit records in dense commit order (DDL is applied to the catalog,
  [ADR-0018](0018-wal-v2-manifest-v2-and-io.md)); `scan`, `fetch`, `get_by_key` at any covered snapshot; durability as a manifest
  component (`durable_state`, `checkpoint`, `recover`, `replay_from`; [ADR-0018](0018-wal-v2-manifest-v2-and-io.md)); incremental
  `prune`. All methods take `&self`; implementations synchronize internally. The trait's
  shape is refined per phase spec; these responsibilities are fixed.
- The authority's memtables and key index are **part of the authority**: a failure there is an
  authority failure and poisons the engine ([ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md)).
- Everything that names the P0 row store goes through the trait: representation builds read
  `Authority::scan`; the automatic query fallback on `NotCovered` goes to the authority.
- Commit conflict checks do **not** go through the authority: the P0 review's requirement that
  every authority answer "changed after" by row and key is met by the engine's recent-change
  table ([ADR-0017](0017-conflict-table-and-two-horizons.md)), which works the same for every authority.
- A **reference implementation** (the P0 version map behind the trait) stays in the codebase;
  an engine configuration runs on references only; row- and column-primary authorities are
  tested against it and against each other (P0 review decision 7). Its durability is a
  full-state checkpoint wrapped as one component; subsequently it is encoded from a pinned
  snapshot in bounded chunks ([ADR-0019](0019-lock-hold-invariant.md)) and the `DurableState` mirror is removed (RFC 0001
  section 8.5). The reference is production code initially and obeys [ADR-0019](0019-lock-hold-invariant.md).
- **Every commit reaches every authority:** the engine applies each commit to every table's
  authority (an empty slice for untouched tables), so every authority's `applied_through`
  equals the last published commit. DDL creating a table creates its authority in the same
  store write hold as the catalog entry, before publication.

## Alternatives considered

- **Keep the row store as the only authority** and columns always derived: rejected by the P0
  review (decision 6).
- **Column-primary later behind a generic interface:** lower risk; the user chose
  column-primary as a P1 goal.

## Consequences

- Two authority implementations share one test suite and the crash loop.
- The P0 row store becomes the reference implementation, not production code.
- Multiple partitions per table (and cross-partition key uniqueness) are deferred.

## Amendment note (2026-11-13)

The trait gains `column_scan(ts, columns, filter) -> Box<dyn ColumnScan>` with a default over
`scan_chunk` (projection and filtering), so a columnar read works on every table; the LSM
authority implements it for column-format runs. `AccessPath::TableColumns` forces it. A third
table storage, `TableStorage::Column` (catalog tag 3), is an LSM table with column-format row
runs ([ADR-0015](0015-column-primary-tables.md) as rewritten); like LSM tables it is `Unsupported` in an engine configured for
references only.

## Amendments (ADR audit, 2026-11-26)

Every ADR was checked against the code on `main` and against later ADRs (P2 decision log row 72).
The body above is unchanged. What it says that is no longer true:

- The single `Authority` trait is replaced by `TableReader`, `ApplySink`, `DurableComponent` and `Gc`, plus `TableStorage` and the probes ([ADR-0024](0024-narrow-table-storage-traits.md) decision 1).
- A commit reaches only the tables it touches; the coverage upper bound is the engine's `visible_ts`, not each authority's `applied_through` ([ADR-0024](0024-narrow-table-storage-traits.md) decision 3).
- Storage is chosen from `EngineConfig` (`RowStorage::{Lsm, Reference, Column}`, `column_primary_tables`), not by `storage = 'row' | 'columnar'` in the definition.
- `Authority::column_scan` is `TableReader::scan` with a projection. Keys are encoded `Key`s and `PartitionId` is removed ([ADR-0025](0025-encoded-keys-and-composite-primary-keys.md)).
- Still holds: one authority per table, conflicts through the recent-change table, the reference authority as the oracle.
