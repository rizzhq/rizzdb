# 0015. Column-primary tables

- **Status:** Proposed
- **Date:** 2026-11-02
- **Phase / spec:** P1 (RFC 0001 section 8.3, questions 3 and 7)
- **Related:** ADR 0007, 0013, 0014, 0016, 0017, 0018

## Context

P0 review decision 6 makes column-primary tables a P1 goal. ADR 0007 defines segments and
delta for a *derived* projection that may lag, be dropped and rebuilt, and falls back to the
row store below its coverage. An authority can do none of that.

## Decision

- A column-primary table is a list of **generations**, each a set of persisted **segments**
  (ADR 0007's format plus a schema version, ADR 0020) with **delete bitmaps that carry
  `commit_ts`**, plus a synchronous **delta** (ADR 0016). No row copy.
- Updates and deletes of segment rows are delta versions; compaction turns them into
  timestamped delete-bitmap entries.
- Compaction at `T0'` publishes a new generation and keeps the old one until the version
  horizon passes `T0'`; a read at `T` uses the newest generation whose lower bound is at or
  below `T`. The authority's lower bound never rises above the version horizon.
- Compaction is forced by delta size or by the WAL volume since its oldest version, so memory
  and WAL retention stay bounded.
- Segments and bitmaps are manifest components with one table checkpoint timestamp; recovery
  loads them and replays the WAL after it into the delta. Compaction goes through the
  checkpointer (ADR 0012's single writer) and becomes authoritative only by a manifest switch.
- The **key index** is the LSM key index implementation of ADR 0014, one instance per table,
  part of the table's authority component (same checkpoint timestamp).
- P1 builds it in two steps: append-only first, then updates and deletes.

## Alternatives considered

- **Append-only only in P1:** smaller; fulfils decision 6 only in part.
- **Key index in memory or inside segments:** memory grows with the table (F7), or lookups
  visit every segment.

## Consequences

- Column-primary point reads and updates go key index → `RowId` → segment position or delta.
- Old generations retain disk space as long as a snapshot older than their upper bound exists:
  at least the read-only guarantee of ADR 0017, longer within its retention budget.
