# 0002. Logical-only WAL with checksummed commit records

- **Status:** Proposed
- **Date:** 2026-10-31
- **Phase / spec:** phase-1
- **Related:** ADR 0001, ADR 0003, ADR 0011, README invariants 2 and 3, README open question 2

## Context

The README asks whether to log only logical commits or to combine them with physical
page/manifest logging. With an in-memory authoritative store (ADR 0001) there are no pages
to protect, so physical logging has nothing to do in P0. We still need an exact definition
of when a commit is durable and how a torn write is detected.

## Decision

- The WAL contains **one record per committed transaction**:
  `CommitRecord { format_version, commit_ts, txn_id, catalog_version, mutations: Vec<RowMutation> }`,
  framed as `len: u32 | crc32c: u32 | payload`.
- WAL records are only written for transactions that passed validation. There are no
  begin, abort or prepare records.
- **A fully written record with a valid CRC is the commit decision.** There is no separate
  commit marker. A commit is durable once the fsync covering its record returns success.
- WAL files are segments `wal-<first_commit_ts>.log`, rolled by size.
- Recovery reads records in order and stops at the first record that is short or fails its
  checksum. That tail is truncated. Any valid record after an invalid one is treated as
  corruption (hard error), not a torn tail.
- Checkpoints contain the full latest committed state at `checkpoint_ts`, published through a
  manifest written with write-temp, fsync, rename, then directory fsync. WAL segments entirely
  below the oldest retained checkpoint can be deleted.
- Structural metadata (segment/index lifecycle, representation catalog) is recorded in the
  manifest, not in the WAL.

## Alternatives considered

- **Logical plus physical page logging:** needed only with a paged store, so not in P0.
- **Separate commit-marker record:** two writes per commit and an extra recovery case, with
  no benefit when the whole record is checksummed.
- **Logging every statement or intent before commit:** useful for long transactions and
  distributed 2PC, but unnecessary single-node.

## Consequences

- Recovery is a simple prefix replay, which makes it easy to test exhaustively.
- Large transactions produce one large record. P0 sets a maximum record size and rejects
  commits above it.
- A paged store or distributed 2PC will require new record kinds. `format_version` in each
  record allows that without breaking existing logs.
