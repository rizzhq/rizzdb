---
id: ADR-0002
title: "Logical-only WAL with checksummed commit records"
status: accepted
created: 2026-10-31
amended-by: [ADR-0018, ADR-0020, ADR-0022, ADR-0023, ADR-0027, ADR-0036, ADR-0051]
note: "amended in Phase 29a (another format is `UnsupportedFormat`)"
issues: [ISS-tnbh, ISS-jqcp]
---

# ADR-0002 — Logical-only WAL with checksummed commit records

- **Status:** Accepted (2026-10-31, with the Phase 1 spec)
- **Audit (2026-11-26):** Amended by ADR-0018, ADR-0022, ADR-0023, ADR-0027, ADR-0036. The body below is the decision as accepted; what no longer
  holds is listed in [Amendments (ADR audit, 2026-11-26)](#amendments-adr-audit-2026-11-26).
- **Amended:** 2026-11-26, Phase 29a: WAL segments and record payloads of another format are refused
  with `Error::UnsupportedFormat { file, kind, found, expected }`
  ([Amendments](#2026-11-26-phase-29a)).
- **Date:** 2026-10-31
- **Phase / spec:** phase-1
- **Related:** ADR-0001, ADR-0003, ADR-0004, ADR-0011, ADR-0012, README invariants 2 and 3, README open question 2

## Context

The README asks whether to log only logical commits or to combine them with physical
page/manifest logging. With an in-memory authoritative store (ADR-0001) there are no pages
to protect, so physical logging has nothing to do in P0. We still need an exact definition
of when a commit is durable, how a torn write is detected, and what a checkpoint contains.

## Decision

### Records

- The WAL contains **one record per committed transaction or DDL statement**, each with a
  unique, dense `commit_ts` (ADR-0003):
  - `CommitRecord { format_version, commit_ts, txn_id, catalog_version, mutations: Vec<RowMutation> }`
  - `CatalogRecord { format_version, commit_ts, catalog_version, change }` (ADR-0012).
- `catalog_version` in a record is the catalog version **current at its `commit_ts`**, not the
  transaction's snapshot version.
- `RowMutation` carries the **full after-image** of the row for insert and update (all
  columns), and only the `RowId` for delete (tombstone). Column diffs are a later
  optimization.
- WAL records are only written for transactions that passed validation. There are no
  begin, abort or prepare records.
- Maximum encoded record size: 16 MiB. Larger commits are rejected with `TransactionTooLarge`.
  Bulk loaders (including the Phase 7 generator) commit in batches through the normal path.

### Framing

- Frame: `len: u32 LE | crc32c: u32 LE | payload`, where the CRC covers `len` and `payload`.
- A frame is **invalid** if `len == 0`, `len` exceeds the maximum, the frame extends past the
  end of the file, the CRC does not match, or the payload does not decode.
- **A fully written, valid record is the commit decision.** There is no separate commit
  marker. A commit is *acknowledged* only after the fsync covering its record returns success.

### Segments

- WAL files are segments `wal-<first_commit_ts>.log`, rolled by size. Segments are **not**
  listed in the manifest. Recovery finds them by listing `wal-*.log` in the directory.
- On rollover the new file is created, then the **directory is fsynced before any record in
  the new segment is acknowledged**.

### Recovery

1. Load the newest valid manifest and its checkpoint, verifying the checkpoint's length and
   CRC recorded in the manifest (ADR-0012).
2. Replay records with `commit_ts > checkpoint_ts` in segment order.
3. **Contiguity:** the first replayed record must have `commit_ts == checkpoint_ts + 1`, and
   each next one `prev + 1`, including across segment boundaries. A gap is a hard error
   (`WalCorrupted`).
4. **Tail:** at the first invalid frame, scan the rest of the *last* segment. If it contains
   only zero bytes or no further valid frame (checked at every following byte offset), the
   tail is torn. If any valid frame follows, or an invalid frame occurs in a non-last segment,
   recovery fails with `WalCorrupted`.
5. **Re-persist:** if any record was replayed or the tail was torn, recovery writes a
   checkpoint at the recovered `visible_ts` and starts a new segment before accepting commits.
   Replayed bytes may be readable without being durable (a failed fsync before a restart), and
   no frame is ever appended after a torn tail. Torn tails are therefore never truncated in
   place; the old segments are deleted once the checkpoint covers them.

### Checkpoints

- The checkpointer takes, **in one step under the commit-section lock** (ADR-0003),
  `checkpoint_ts = visible_ts`, a pin at it, a copy of the catalog at that point, and the
  values of `next_sequence` and `next_txn_id`. Row versions are then read through the pin
  outside the lock. This ties every part of the checkpoint to the same `checkpoint_ts`.
- A checkpoint is the full latest committed state at `checkpoint_ts` (the primary-key map is
  not stored; it is rebuilt from the rows on load):
  - per table, every live row's latest version **with its original `commit_ts`** (deleted
    rows are omitted),
  - the full catalog at the checkpoint's `catalog_version`,
  - the high-water marks `next_sequence` per partition and `next_txn_id` (ADR-0004).
- The checkpoint file is written and fsynced, and the directory fsynced, **before** a
  manifest that references it is published (ADR-0012).
- The manifest references exactly one checkpoint. A WAL segment may be deleted only if all of
  its records are `<= checkpoint_ts` of that checkpoint, which is the case when the next
  segment's `first_commit_ts <= checkpoint_ts + 1`. Secondary representations do not hold back
  WAL deletion, because in P0 they are rebuilt after recovery (ADR-0012).

## Alternatives considered

- **Logical plus physical page logging:** needed only with a paged store, so not in P0.
- **Separate commit-marker record:** two writes per commit and an extra recovery case, with
  no benefit when the whole record is checksummed.
- **Logging every statement or intent before commit:** useful for long transactions and
  distributed 2PC, but unnecessary single-node.
- **Treating any invalid frame as a torn tail:** silently drops valid later commits after
  bit rot in the middle of the log.

## Consequences

- Recovery is a simple prefix replay with explicit gap and corruption detection, which makes
  it easy to test exhaustively.
- A record that was written but whose fsync did not return success may or may not survive
  a crash. The caller gets `CommitOutcomeUnknown` (ADR-0003), and tests accept either outcome.
- A paged store or distributed 2PC will require new record kinds. `format_version` in each
  record allows that without breaking existing logs.

## Amendment note (Phase 19, 2026-11-14)

The P0 WAL format (format 1: no segment salt, no `kind_version`) and the P0 checkpoints are no
longer read: the format 1 upgrade (ADR-0018) was removed in Phase 19 by decision D2 ([P2
plan](../archive/p2-plan.md), "Decisions"; [Phase 19 spec](../archive/phases/phase-19-engine-decomposition.md)).
A database holding them is refused with `Unsupported` naming the file and its format, and
`create` refuses its directory; no file is removed. The record layout and recovery rules of this
ADR hold for format 2 as ADR-0018 amends them.

## Amendments (ADR audit, 2026-11-26)

Every ADR was checked against the code on `main` and against later ADRs (P2 decision log row 72).
The body above is unchanged. What it says that is no longer true:

- Update records: besides full after-images there is a partial-column record, `MutationOp::Patch { base_ts, slots }` (ADR-0027).
- Framing: segments have a salted header and frames carry `synced_through`; the segment format is 6 (`SEGMENT_FORMAT`) and older formats are refused (ADR-0018, ADR-0023 decision 5).
- A valid frame after an invalid one is no longer always corruption: it is accepted as a torn group when `synced_through` allows it (ADR-0023 decision 5).
- One full checkpoint with replay from `checkpoint_ts + 1` is replaced by per-component `replay_from` in the manifest (ADR-0018, ADR-0022, ADR-0036).
- A commit is not always acknowledged only after fsync: `Durability::Async` exists (ADR-0023 decision 4).
- Still holds: the WAL is logical only, one record per commit or DDL, a 16 MiB record limit, a torn tail is never truncated in place.

### 2026-11-26, Phase 29a

The Amendment note (Phase 19)'s "refused with `Unsupported` naming the file and its format"
no longer holds: a WAL segment or record payload of another format, older or newer, is refused
with `Error::UnsupportedFormat { file, kind, found, expected }`, and a manifest-less directory
that holds data with `ManifestMissing` ([Phase 29a spec](../archive/phases/phase-29a-deletion.md),
"Format check"; see ADR-0036 and ADR-0018).

### 2026-12-09, ISS-tnbh, ISS-jqcp (ADR-0051)

Direct-run `Engine::bulk_load` on an empty, unindexed LSM table (`ADR-0051`) is the sole
WAL-bypassing write path: it installs deep runs directly in an atomic manifest checkpoint at
`load_ts = t0 + 1` and advances the WAL watermark (`Durable::advance_for_bulk_load`) without
emitting per-row WAL records. Every normal OLTP transaction, DDL change, and fallback
`bulk_load_batched` write remains logical-WAL-only.
