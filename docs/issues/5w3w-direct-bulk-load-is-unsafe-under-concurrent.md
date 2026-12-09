---
id: ISS-5w3w
title: "Direct bulk_load is unsafe under concurrent writers: duplicate primary keys, lost commits after a crash"
status: planned
priority: P0
milestone: MS-0019
depends: []
split-from: ISS-w2e6
created: 2026-12-09
---

# ISS-5w3w — Direct bulk_load is unsafe under concurrent writers: duplicate primary keys, lost commits after a crash

## Goal

The direct-run `bulk_load` path (ADR-0051) breaks two invariants ([the review](../reviews/2026-12-09-fable.md), findings A1 to A4).

- **A1, reproduced:** it does not record its rows in the conflict table, so a transaction that
  began before the load inserts a loaded key and commits: two live rows with one primary key
  (`COUNT(*)` 101 after a load of 100 and one insert; row and column storage).
- **A2, reproduced with a widened window:** it raises every other table's `replay_from` to
  `load_ts` although a commit between that table's freeze and the checkpoint capture is kept in
  the WAL; after a crash that acknowledged commit is gone (80 of 120 runs with a 20 ms window,
  0 of 1,500 without).
- **A3, from the code:** `next_sequence == 0` is checked, then stored blindly, while
  `Txn::insert` allocates lock-free: a `RowId` collision.
- **A4:** a load fails with `WriteConflict` on any concurrent commit, after consuming its rows.

When this closes: a load racing writers of the same and of other tables, with a crash at any
point, keeps primary keys unique and every acknowledged commit; a differential test with
concurrent writers and crashes proves it. Until then every `bulk_load` takes the batched path.
