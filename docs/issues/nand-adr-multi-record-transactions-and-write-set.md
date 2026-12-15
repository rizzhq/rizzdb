---
id: ISS-nand
title: "ADR: multi-record transactions and write-set spill"
status: done
priority: P1
milestone: MS-0036
depends: []
created: 2026-12-15
adrs: [ADR-0081]
closed: 2026-12-15
---

# ISS-nand — ADR: multi-record transactions and write-set spill

## Goal

A transaction must fit one 16 MiB WAL record and its write set lives in memory, so a large `UPDATE` or `INSERT ... SELECT` fails with `TransactionTooLarge`. Write the ADR for chunked WAL records with a final commit record, recovery of incomplete transactions, the spilled write set a transaction reads its own writes from, and the WAL format change ([target architecture](../target-architecture.md) section 4).

## Outcome

ADR-0081 fixes large transactions for MS-0039:

- **Write set:** charged to the transaction's memory account; above a threshold it spills to
  private sorted run files that the transaction reads its own writes from.
- **WAL:** chunk frames tagged with the transaction id and without a timestamp, made valid by a
  timestamped commit frame carrying the chunk count and a checksum; segment format 8, payload
  format 7.
- **Commit:** chunks are appended outside the commit lock; validation runs in passes with a
  bounded final window under the lock; publish installs the private runs as level-0 runs.
- **Recovery:** chunks without a commit frame are discarded; a commit frame with missing chunks
  is corruption; WAL segments holding chunks of unfinished transactions are retained.
- A transaction that fits one frame is unchanged.
