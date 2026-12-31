# ADR-0013 — Authority interface and per-table storage

- **Status:** accepted
- **Created:** 2026-11-02
- **Supersedes:** [ADR-0001](0001-in-memory-authoritative-row-store.md)
- **Amended by:** [ADR-0015](0015-column-primary-tables.md), [ADR-0024](0024-narrow-table-storage-traits.md), [ADR-0025](0025-encoded-keys-and-composite-primary-keys.md), [ADR-0091](0091-move-lsm-authority-into-rizzdb-store-and-make.md)
- **Related:** [ADR-0002](0002-logical-only-wal.md), [ADR-0005](0005-snapshot-isolation-first-committer-wins.md), [ADR-0012](0012-catalog-ddl-and-manifest.md)

## Context

[ADR-0001](0001-in-memory-authoritative-row-store.md) made an in-memory row map the only authoritative representation. Supporting datasets
larger than memory and column-primary tables requires decoupling the engine from that map: commit
validation, representation builds, checkpoints, recovery and query fallback previously named the
in-memory row store directly.

## Decision

- Every table has exactly one **authority**, chosen at `CREATE TABLE` with
  `storage = 'row' | 'columnar'` (default `row`), with a single partition per table.
- The authority implements one trait: coverage `[lower,
  applied_through]` with `lower` never above the version horizon (ADR-0017); `key_owner(ts,
  key)` for uniqueness checks outside the commit section; `next_sequence`; an infallible
  synchronous `apply` of commit records in dense commit order (DDL is applied to the catalog,
  [ADR-0018](0018-wal-v2-manifest-v2-and-io.md)); `scan`, `fetch`, `get_by_key` at any covered snapshot; durability as a manifest
  component (`durable_state`, `checkpoint`, `recover`, `replay_from`; [ADR-0018](0018-wal-v2-manifest-v2-and-io.md)); incremental
  `prune`. All methods take `&self`; implementations synchronize internally. The trait's
  exact method signatures may evolve, while these responsibilities remain fixed.
- The authority's memtables and key index are **part of the authority**: a failure there is an
  authority failure and poisons the engine ([ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md)).
- Everything that previously named the in-memory row store goes through the trait: representation builds read
  `Authority::scan`; the automatic query fallback on `NotCovered` goes to the authority.
- Commit conflict checks do **not** go through the authority: the requirement that
  every authority answer "changed after" by row and key is met by the engine's recent-change
  table ([ADR-0017](0017-conflict-table-and-two-horizons.md)), which works the same for every authority.
- A **reference implementation** ([ADR-0001](0001-in-memory-authoritative-row-store.md)'s version map behind the trait) stays in the codebase;
  an engine configuration runs on references only, and row- and column-primary authorities are
  tested against it and against each other. Its durability is a
  full-state checkpoint wrapped as one component; subsequently it is encoded from a pinned
  snapshot in bounded chunks ([ADR-0019](0019-lock-hold-invariant.md)) and the `DurableState` mirror is removed.
  The reference store obeys [ADR-0019](0019-lock-hold-invariant.md).
- **Every commit reaches every authority:** the engine applies each commit to every table's
  authority (an empty slice for untouched tables), so every authority's `applied_through`
  equals the last published commit. DDL creating a table creates its authority in the same
  store write hold as the catalog entry, before publication.

## Alternatives considered

- **Keep the row store as the only authority** and columns always derived: forces analytical tables
  to pay full row-store storage and write amplification.
- **Defer column-primary tables behind a generic interface:** lower immediate risk, but validating the
  trait boundary against both row-primary and column-primary authorities immediately prevents row-biased assumptions.

## Consequences

- Two authority implementations share one test suite and the crash loop.
- The in-memory row store becomes the reference implementation rather than the default production store.
- Multiple partitions per table (and cross-partition key uniqueness) are deferred.

## Amendments

### 2026-11-13

The trait gains `column_scan(ts, columns, filter) -> Box<dyn ColumnScan>` with a default over
`scan_chunk` (projection and filtering), so a columnar read works on every table; the LSM
authority implements it for column-format runs. `AccessPath::TableColumns` forces it. A third
table storage, `TableStorage::Column` (catalog tag 3), is an LSM table with column-format row
runs ([ADR-0015](0015-column-primary-tables.md) as rewritten); like LSM tables it is `Unsupported` in an engine configured for
references only.

### 2026-11-26

Changes from the initial decision:

- The single `Authority` trait is replaced by `TableReader`, `ApplySink`, `DurableComponent` and `Gc`, plus `TableStorage` and the probes ([ADR-0024](0024-narrow-table-storage-traits.md) decision 1).
- A commit reaches only the tables it touches; the coverage upper bound is the engine's `visible_ts`, not each authority's `applied_through` ([ADR-0024](0024-narrow-table-storage-traits.md) decision 3).
- Storage is chosen from `EngineConfig` (`RowStorage::{Lsm, Reference, Column}`, `column_primary_tables`), not by `storage = 'row' | 'columnar'` in the definition.
- `Authority::column_scan` is `TableReader::scan` with a projection. Keys are encoded `Key`s and `PartitionId` is removed ([ADR-0025](0025-encoded-keys-and-composite-primary-keys.md)).
- Still holds: one authority per table, conflicts through the recent-change table, the reference authority as the oracle.

### 2026-12-18 — [ADR-0091](0091-move-lsm-authority-into-rizzdb-store-and-make.md)

Extracts `LsmAuthority` into `crates/rizzdb-store` and gates `RefAuthority` (`RowStorage::Reference`) behind `#[cfg(feature = "testing")]`.
