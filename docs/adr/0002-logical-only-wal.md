# ADR-0002 — Logical-only WAL with checksummed commit records

- **Status:** accepted
- **Created:** 2026-10-31
- **Related:** [ADR-0001](0001-in-memory-authoritative-row-store.md), [ADR-0003](0003-single-commit-sequencer.md), [ADR-0011](0011-deterministic-io-and-simulation.md), [ADR-0020](0020-stable-column-ids-and-schema-evolution.md), [ADR-0023](0023-group-commit-and-watermarks.md), [ADR-0036](0036-manifest-edit-log.md), [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md), [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md)

## Context

Durability can log physical pages (ARIES-style) or logical committed mutations. Because RizzDB's
storage builds on immutable LSM runs and a versioned manifest rather than mutable in-place pages,
physical page logging adds complexity without protecting any on-disk structure. Recovery still
requires an unambiguous commit boundary, bit-rot detection, and strict timestamp contiguity.

## Decision

Record durability strictly through a **logical-only WAL of checksummed, self-contained commit
records**:

- **Logical commit records:** Each committed transaction or DDL writes one CRC-32C-framed logical
  record carrying its dense `commit_ts` ([ADR-0003](0003-single-commit-sequencer.md)) and logical
  row/catalog mutations (with chunked WAL records for oversized transactions per
  [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md)). Uncommitted ordinary
  transactions write no begin/prepare/abort records.
- **Self-contained commit boundary:** A complete, CRC-valid frame *is* the commit decision (no
  separate commit marker); a `Sync` commit is acknowledged only after the covering `fsync` returns
  success.
- **Strict prefix recovery:** Recovery replays WAL segments strictly contiguously from the latest
  manifest's `replay_from + 1`. Gaps and mid-log corruption fail closed with `WalCorrupted`; only
  unsynced trailing tears in the final segment are discarded, and recovery rolls a fresh segment
  rather than appending after a tear.

## Alternatives considered

- **Physical or physiological page logging (ARIES):** Unnecessary without mutable in-place heap or
  B-tree pages; couples WAL format to storage layout and doubles durability machinery.
- **Separate commit-marker records:** Adds an extra write and recovery state per commit without
  benefit once each frame carries an end-to-end checksum.
- **Treating any invalid frame as a torn tail:** Silently drops valid committed data after mid-log
  bit rot.

## Consequences

- One logical durability stream serves row-primary LSMs, column-primary LSMs, and derived indexes
  alike, and deterministic crash simulation ([ADR-0011](0011-deterministic-io-and-simulation.md))
  can exhaustively verify prefix replay and corruption detection.
- Any commit whose `fsync` fails returns `CommitOutcomeUnknown` because bytes may or may not have
  reached persistent media.

*Current specification:* [Storage & WAL](../internals/storage-and-wal.md).
