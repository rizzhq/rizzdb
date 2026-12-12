---
id: ISS-rqyp
title: "Preserve case for quoted savepoint names in rollback and release"
status: planned
priority: P0
milestone: MS-0027
depends: []
created: 2026-12-12
---

# ISS-rqyp — Preserve case for quoted savepoint names in rollback and release

## Goal

A successful ROLLBACK TO can preserve a write the caller explicitly rolled back.
Inside BEGIN, insert 1, SAVEPOINT "A", insert 2, SAVEPOINT "a", insert 3, ROLLBACK TO "A",
then COMMIT. An independent reader sees 1 and 2 on both layouts. PostgreSQL 16.2 retains
only 1. See [Astra's probe](../reviews/2026-12-12-astra/probe.py).

Normalize unquoted names once at parsing and retain the decoded case of quoted names.
Use that identity for save, release and rollback. Preserve stack semantics when equal
names shadow one another.

## Tests

Exercise distinct quoted names, unquoted A and a, mixed quoted and unquoted spellings,
escaped quotes, release of the inner name, repeated rollback and rollback after an error.
Check the rows from another session after commit and again after reopening on both layouts.
