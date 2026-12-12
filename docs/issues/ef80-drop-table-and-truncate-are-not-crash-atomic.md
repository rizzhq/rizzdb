---
id: ISS-ef80
title: "DROP TABLE and TRUNCATE are not crash-atomic: SIGKILL leaves the table without some UNIQUE indexes"
status: planned
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-12
---

# ISS-ef80 — DROP TABLE and TRUNCATE are not crash-atomic: SIGKILL leaves the table without some UNIQUE indexes

## Goal

Finding 2 of the [2026-12-12-claude review](../reviews/2026-12-12-claude.md). `drop_table` and `truncate_table` (`crates/rizzdb-txn/src/ddl.rs`) append
one WAL frame per `DropIndex`, then `DropTable` (and for `TRUNCATE` also `CreateTable`,
`CreateIndex`…, `IndexReady`), each with its own `commit_ts`, and fsync once at the end. Recovery
accepts any valid frame prefix, so a `SIGKILL` (or a segment rollover / power loss) in the middle
replays a half-applied statement. `docs/reviews/2026-12-12-claude/ddl_crash.py` with a 40-index
table reproduced it in 2 of 25 kills for each statement: an unacknowledged `DROP TABLE` left the
table and its row but only 23/40 and 30/40 `UNIQUE` indexes; an unacknowledged `TRUNCATE` left an
empty table with 17/40 and 33/40. The lost constraints are never restored and duplicates are
accepted afterwards.

When this closes, `DROP TABLE` and `TRUNCATE` are all-or-nothing across a crash (a single catalog
record as for `CreateTableWithIndexes`, or an equivalent grouping), a mid-sequence
`TransactionTooLarge` cannot leave unpublished records in the WAL, and a crash test covers both
statements on a multi-index table.
