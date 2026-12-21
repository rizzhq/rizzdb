---
id: ISS-20c3
title: "Stale delete pre-image after a lock-wait retry permanently corrupts a bitmap index"
status: planned
priority: P0
depends: []
created: 2026-12-21
---

# ISS-20c3 — Stale delete pre-image after a lock-wait retry permanently corrupts a bitmap index

## Goal

Reported as finding 5 of the [2026-12-21 review](../reviews/2026-12-21-claude.md).

`Txn::rollback_to_fresh_snapshot` (`crates/rizzdb-txn/src/txn/mod.rs:641-655`) does not clear
`delete_preimages` (`txn/mod.rs:163`), which commit preparation later uses for index deltas
(`crates/rizzdb-txn/src/txn/commit.rs:617`). After a first-statement `DELETE` that waited on a
lock and was retried, the transaction commits a bitmap delta built from the stale pre-image.
From then on every bitmap-path query on that value fails for all sessions with `XX000`
(`engine bug: index row RowId(19901) is not visible`, `txn/mod.rs:1452`) while a full scan
returns the correct rows. The corruption is persistent.

Reproducer (deterministic, three sessions):
[`TXN-stale-delete-preimage.py`](../reviews/2026-12-21-claude/TXN-stale-delete-preimage.py).

When this closes: the retry resets every piece of per-transaction state (one constructor-style
reset instead of field-by-field clearing), the reproducer passes, `VERIFY DATABASE` detects a
bitmap entry pointing at an invisible row, and an index pointing at an invisible row degrades to
a recheck or a reported corruption instead of a panic in the connection thread.
