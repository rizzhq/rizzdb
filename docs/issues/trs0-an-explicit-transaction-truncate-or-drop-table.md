---
id: ISS-trs0
title: "An explicit-transaction TRUNCATE or DROP TABLE fails when the table got commits after its snapshot"
status: in-progress
priority: P0
milestone: MS-0032
depends: []
created: 2026-12-15
adrs: [ADR-0017]
---

# ISS-trs0 — An explicit-transaction TRUNCATE or DROP TABLE fails when the table got commits after its snapshot

## Goal

Audit D2-F1/F2. `TRUNCATE t` (and `DROP TABLE t`) inside an explicit transaction stages a
new empty table; commit validation checks only the transaction's own row writes, so a row
another session inserted and committed after the snapshot is silently lost when the
transaction commits (`INSERT INTO archive SELECT * FROM t; TRUNCATE t;`). PostgreSQL blocks the
insert instead. When it closes, such a commit fails with a serialization error whenever the
table got a commit after the transaction's snapshot.
