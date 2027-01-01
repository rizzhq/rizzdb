# ADR-0029 — Ordered secondary indexes as trees of the table

- **Status:** accepted
- **Created:** 2026-11-16
- **Amended by:** [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md)
- **Related:** [ADR-0005](0005-snapshot-isolation-first-committer-wins.md), [ADR-0008](0008-bitmap-index-candidate-superset.md), [ADR-0014](0014-lsm-row-store.md), [ADR-0017](0017-conflict-table-and-two-horizons.md), [ADR-0019](0019-lock-hold-invariant.md), [ADR-0036](0036-manifest-edit-log.md), [ADR-0041](0041-foundation-crate-and-index-crate.md)

## Context

Transactional workloads require ordered range scans and synchronous uniqueness enforcement on
secondary columns. Asynchronous derived indexes ([ADR-0008](0008-bitmap-index-candidate-superset.md))
lag behind commits, require row rechecks, and cannot decide uniqueness at commit time under
Snapshot Isolation + first-committer-wins ([ADR-0005](0005-snapshot-isolation-first-committer-wins.md)).

## Decision

Implement each ordered secondary index as **an authoritative LSM tree (`Tree::Index`) belonging to
its table**:

- **Synchronous MVCC parity:** Ordered index trees share the table's memtable generation, flush,
  compaction, manifest entry, and published root. Commits apply index deltas synchronously at
  `commit_ts`, so snapshot reads agree with rows by construction with **zero recheck**.
- **RowId-suffixed entry layout:** Entries encode `enc(k1, …, kn) || RowId.sequence` (with prefix
  Bloom filters over `enc(k1, …, kn)`), keeping every row's entry unique even in non-unique
  indexes and supporting unique-constraint probes and online builds in one uniform format.
- **FCW uniqueness & schema fencing:** Unique indexes enforce uniqueness against both the
  transaction snapshot and `ConflictTable` ([ADR-0017](0017-conflict-table-and-two-horizons.md)).
  Per-table `index_version` forces in-flight writers across `CREATE`/`DROP INDEX` to retry with
  `SchemaChanged`, guaranteeing every commit computes deltas for the exact active index set.
- **No `INCLUDE` covering columns:** Entries store indexed keys and `RowId`; non-indexed columns
  fetch via batched `multi_get`.

## Alternatives considered

- **Asynchronous derived representations:** Cannot enforce commit-time uniqueness and require
  coverage waits and row rechecks on every read.
- **Point-form unique trees (`enc(tuple) -> owner`):** Cannot represent two owners of a duplicate
  tuple simultaneously during online backfill validation without doubling build I/O.
- **Entries keyed by primary key instead of `RowId`:** Wider keys (up to 16 columns vs. 8-byte
  `RowId`) and couples secondary indexes to mutable primary keys.
- **Separate B-tree index engine:** Duplicates flush, compaction, caching, manifest, and recovery
  machinery already unified by [ADR-0014](0014-lsm-row-store.md).

## Consequences

- Ordered index reads are exact MVCC snapshot reads without recheck, and tables without ordered
  indexes pay zero commit-path overhead.
- Each modified indexed tuple adds one keylog write per commit; adding or dropping an ordered
  index triggers a single retryable `SchemaChanged` for concurrent writers.

*Current specification:* [Indexes & Derived Segments](../internals/indexes-and-segments.md).

## Amendments

### 2026-12-16 — [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md)

Reuses ordered unique secondary-index trees (`Tree::Index`) as the primary-key index implementation.
