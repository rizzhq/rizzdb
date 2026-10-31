# 0004. Timestamps and identifiers

- **Status:** Proposed
- **Date:** 2026-10-31
- **Phase / spec:** phase-0
- **Related:** ADR 0003, README invariant 4, README "Logical identity and MVCC"

## Context

The README requires transaction IDs, commit timestamps, schema versions and
representation-local identifiers to stay separate concepts, and requires `RowId` to be
independent of physical location. These types appear in every crate, so they must be fixed
in Phase 0.

## Decision

- `Timestamp(u64)`: a single-node monotonic logical counter. `0` means "before any commit".
  Only the commit sequencer (ADR 0003) produces new commit timestamps.
- `TxnId(u64)`: a separate monotonic counter, never used or compared as a timestamp, and
  never reused within one database lifetime (restored from the WAL and checkpoint at recovery).
- `RowId { partition_id: u32, sequence: u64 }`: `sequence` is allocated per partition at
  insert time and never reused, even after deletion. The next value is recovered as
  `max(seen) + 1`.
- `Snapshot { read_ts: Timestamp, catalog_version: u64 }`.
- `CatalogVersion(u64)`: incremented by DDL. It is a separate concept from timestamps.
- All IDs are newtypes. No raw `u64` crosses a crate boundary.
- Representation-local positions (segment ordinal, bitmap bit) are separate types that map
  to `RowId` and are never exposed in the query API.

## Alternatives considered

- **Hybrid logical clocks or wall-clock timestamps:** needed for the distributed runtime, not
  for P0. A newtype makes a later change local.
- **Using `TxnId` as the commit order:** conflates start order with commit order and breaks
  SI reasoning.

## Consequences

- P0 runs a single partition per table (`partition_id = 0`), but the type is ready for more.
- Changing to HLC timestamps later changes how timestamps are produced, not the visibility
  rule.
