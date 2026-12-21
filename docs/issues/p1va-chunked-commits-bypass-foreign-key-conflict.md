---
id: ISS-p1va
title: "Chunked commits bypass foreign-key conflict detection and commit orphan child rows"
status: planned
priority: P0
depends: []
created: 2026-12-21
---

# ISS-p1va — Chunked commits bypass foreign-key conflict detection and commit orphan child rows

## Goal

Reported as finding 4 of the [2026-12-21 review](../reviews/2026-12-21-claude.md).

`commit_chunked` records only `record_chunked(conflict_summary)`
(`crates/rizzdb-txn/src/txn/commit.rs:1469`) where the normal path records `key_refs`
(`commit.rs:1048-1057`), so `index_referenced_after`
(`crates/rizzdb-txn/src/conflict.rs:400-408`) cannot see a chunked commit. An autocommit `COPY`
of more than 4 MiB into a foreign-key child table and a concurrent transaction deleting the
parent both commit: a 10-row `COPY` gives the deleter `40001`, a 12,000-row `COPY` leaves
`orphans=12000`. This contradicts the concurrent FK integrity claim in
`docs/postgresql-compatibility.md`.

Reproducer:
[`TXN-fk-chunked-commit-orphans.py`](../reviews/2026-12-21-claude/TXN-fk-chunked-commit-orphans.py).

When this closes: chunked commits record the parent keys they reference so a concurrent parent
delete or key update conflicts in either commit order, and the concurrent FK tests run on both
the normal and the chunked commit path.
