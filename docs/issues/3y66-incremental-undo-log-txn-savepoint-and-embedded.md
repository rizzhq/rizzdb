---
id: ISS-3y66
title: "Incremental undo-log Txn::savepoint and embedded INSERT RETURNING statement atomicity"
status: planned
priority: P1
milestone: MS-0028
depends: []
created: 2026-12-12
---

# ISS-3y66 — Incremental undo-log Txn::savepoint and embedded INSERT RETURNING statement atomicity

## Goal

Findings 12 and 13 (part 1) of the [2026-12-12-claude review](../reviews/2026-12-12-claude.md).
`Txn::savepoint` (`crates/rizzdb-txn/src/txn/mod.rs`) deep-clones the entire transaction write set
and conflict/key-ref sets on every statement, causing $O(N^2)$ per-statement cost inside explicit
transactions (8,000 single-row `UPDATE`s take 4.7 s vs 0.8 s on PostgreSQL). To work around that
overhead, single-row `INSERT ... RETURNING` skipped statement savepoints, leaving a written row in
an open embedded transaction if evaluating `RETURNING` fails.

Replace deep-clone savepoints with an incremental undo-log ($O(1)$ savepoint creation/release,
$O(\Delta)$ rollback proportional only to mutations since the savepoint), remove the unsafe
single-row `INSERT ... RETURNING` savepoint bypass, and add linear-scaling + embedded
`INSERT ... RETURNING` rollback regression tests.
