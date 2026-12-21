---
id: ISS-0yxa
title: "Chunked COPY commit that spills the memtable mid-commit panics the engine and leaves the database unopenable"
status: planned
priority: P0
depends: []
created: 2026-12-21
---

# ISS-0yxa — Chunked COPY commit that spills the memtable mid-commit panics the engine and leaves the database unopenable

## Goal

Reported as finding 1 of the [2026-12-21 review](../reviews/2026-12-21-claude.md).

An autocommit `COPY` above the 4 MiB write-set spill threshold into a table whose memtable still
holds an older unflushed commit panics at `crates/rizzdb-store/src/lsm/durable.rs:417`
(`engine bug: a flush breaks L0 order`), poisons the engine, and — because the commit record is
already in the WAL — makes every later open and `rizzdb-server verify` panic the same way (exit
101). One connection, no concurrency: one acknowledged seed row plus a ~30 MiB `COPY` of
incompressible rows, or two ~13.5 MiB `COPY`s (the first one acknowledged and lost with the rest).
`check_shape` (`crates/rizzdb-lsm/src/version.rs:98-111`) tolerates equal timestamps in adjacent
L0 runs only when both runs hold a single timestamp; a chunked commit streamed into a non-empty
memtable produces runs `[older, c]` and `[c, c]`. Recovery replay takes the same path
(`crates/rizzdb-txn/src/recovery.rs:1056-1064`).

Reproducer: [`DUR-copy-midcommit-spill-brick.py`](../reviews/2026-12-21-claude/DUR-copy-midcommit-spill-brick.py)
(output in [`DUR-copy-midcommit-spill-brick.txt`](../reviews/2026-12-21-claude/DUR-copy-midcommit-spill-brick.txt)).

When this closes: a chunked commit of any size into a table with unflushed older commits
succeeds at run time and on replay, a data directory already holding such a WAL opens again, and
a regression test covers the mid-commit memtable spill in row and column storage, including
crash recovery of that commit.
