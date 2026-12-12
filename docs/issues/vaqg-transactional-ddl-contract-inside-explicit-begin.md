---
id: ISS-vaqg
title: "Transactional DDL contract inside explicit BEGIN ... ROLLBACK blocks"
status: planned
priority: P1
milestone: MS-0028
depends: [ISS-ef80]
created: 2026-12-12
---

# ISS-vaqg — Transactional DDL contract inside explicit BEGIN ... ROLLBACK blocks

## Goal

Finding 9 of the [2026-12-12-claude review](../reviews/2026-12-12-claude.md). Today,
`BEGIN; DROP TABLE tx; ROLLBACK;` executes `DROP TABLE` immediately via auto-commit (because the
explicit transaction has no buffered DML writes yet) and then answers `ROLLBACK` with success while
`tx` is permanently gone. Meanwhile ORM migration tools (`sqlx`, Alembic, Drizzle) wrap
`CREATE TABLE` migrations inside `BEGIN ... COMMIT`.

Eliminate silent non-rollbackable destructive DDL inside explicit transactions by designing and
implementing a sound transactional DDL contract (either full transactional DDL over staged catalog
batches + atomic WAL commit, or safe rejection policy agreed with the user), documented in an ADR
and verified across `pgwire`, embedded `Connection`, `ROLLBACK`, `SAVEPOINT`, and ORM suites.
