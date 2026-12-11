---
id: ISS-rsef
title: "Fix DROP INDEX vs compaction task panic, missing-WAL detection, and backup CRC checks"
status: planned
priority: P0
milestone: MS-0021
depends: []
created: 2026-12-11
---

# ISS-rsef — Fix DROP INDEX vs compaction task panic, missing-WAL detection, and backup CRC checks

## Goal

Reproduced P0 liveness defect and durability gaps from
[2026-12-11-claude.md](../reviews/2026-12-11-claude.md) (Finding 2 + Durability section):

1. `DROP INDEX` racing background compaction triggers `engine bug: no Index(IndexId(N)) tree` in
   `lsm/compact.rs`, permanently killing the table's background maintenance task until restart.
   Handle dropped trees gracefully during compaction with a concurrent DDL+writers regression test.
2. Opening a database whose WAL segments were all deleted silently opens at checkpoint state instead
   of returning corruption (`WalCorrupted`); reject an empty WAL segment set when the manifest
   expects an active tail.
3. Verify segment CRCs during online backup export so corrupt sealed segments cannot silently
   produce truncated exports.
