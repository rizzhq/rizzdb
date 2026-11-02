# 0017. Recent-change table for conflicts, and two horizons

- **Status:** Proposed
- **Date:** 2026-11-02
- **Phase / spec:** P1 (RFC 0001 sections 8.1, 8.5, question 11)
- **Related:** amends ADR 0005, 0006

## Context

Commit validation asks the row store whether a row or key changed after `read_ts`. With paged
or columnar authorities that would mean I/O under the commit mutex. A single GC horizon also
lets one long-lived snapshot hold every resource, memory included.

## Decision

- **Recent-change table:** in memory, `RowId → last commit_ts` and `key → last commit_ts`
  (inserts, updates and deletes), written in the commit section, read by validation only.
  Uniqueness at insert time uses `Authority::key_owner` at the transaction's snapshot, outside
  the commit section.
- **Two horizons:**
  - *Conflict horizon* = the oldest read-write transaction's `read_ts`. Prunes the
    recent-change table.
  - *Version horizon* = the oldest snapshot of any kind. Bounds old versions, retained
    generations, delete bitmaps and key-owner history.
- **Pin policy:** read-write transactions have a hard age limit (default 15 minutes,
  configurable): past it they fail with `SnapshotTooOld`. Read-only snapshots are guaranteed
  24 hours (configurable); afterwards they live while the data they retain on disk fits a
  budget; under pressure only the oldest is revoked (`SnapshotTooOld` on its next read). Pins
  record their creation time; in-memory parts a long read-only snapshot would hold are flushed
  to disk.

## Alternatives considered

- **One hard age limit for all snapshots:** forbids long analytical queries.
- **Unbounded pins** (PostgreSQL): nothing fails; memory and disk grow without bound.

## Consequences

- Validation never does I/O; its memory is bounded by 15 minutes of writes.
- Disks must hold up to a day of version churn in the worst case; metrics show the oldest
  snapshot's age and the retained bytes.
