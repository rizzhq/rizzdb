---
id: ISS-trs0
title: "An explicit-transaction TRUNCATE or DROP TABLE fails when the table got commits after its snapshot"
status: done
priority: P0
milestone: MS-0032
depends: []
created: 2026-12-15
adrs: [ADR-0017]
closed: 2026-12-15
---

# ISS-trs0 — An explicit-transaction TRUNCATE or DROP TABLE fails when the table got commits after its snapshot

## Goal

Audit D2-F1/F2. `TRUNCATE t` (and `DROP TABLE t`) inside an explicit transaction stages a
new empty table; commit validation checks only the transaction's own row writes, so a row
another session inserted and committed after the snapshot is silently lost when the
transaction commits (`INSERT INTO archive SELECT * FROM t; TRUNCATE t;`). PostgreSQL blocks the
insert instead. When it closes, such a commit fails with a serialization error whenever the
table got a commit after the transaction's snapshot.

## Outcome

Commit validation of a staged `TRUNCATE`/`DROP TABLE` now fails with a write conflict
(serialization error) when the table got a commit or a bulk load after the transaction's
snapshot, so another session's committed rows are never silently dropped. ADR-0017 amended;
regression test `dropping_a_table_written_after_the_snapshot_conflicts` (fails without the
fix).
