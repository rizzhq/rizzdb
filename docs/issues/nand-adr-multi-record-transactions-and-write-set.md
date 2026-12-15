---
id: ISS-nand
title: "ADR: multi-record transactions and write-set spill"
status: planned
priority: P1
milestone: MS-0036
depends: []
created: 2026-12-15
---

# ISS-nand — ADR: multi-record transactions and write-set spill

## Goal

A transaction must fit one 16 MiB WAL record and its write set lives in memory, so a large `UPDATE` or `INSERT ... SELECT` fails with `TransactionTooLarge`. Write the ADR for chunked WAL records with a final commit record, recovery of incomplete transactions, the spilled write set a transaction reads its own writes from, and the WAL format change ([target architecture](../target-architecture.md) section 4).
