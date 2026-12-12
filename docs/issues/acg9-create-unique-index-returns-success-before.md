---
id: ISS-acg9
title: "CREATE UNIQUE INDEX returns success before validation: duplicates committed, failed index silently dropped"
status: planned
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-12
---

# ISS-acg9 — CREATE UNIQUE INDEX returns success before validation: duplicates committed, failed index silently dropped

## Goal

Finding 1 of the [2026-12-12-claude review](../reviews/2026-12-12-claude.md). Over `pgwire`, `CREATE UNIQUE INDEX` on a populated table returns
`CREATE INDEX` as soon as the build is registered (`crates/rizzdb-query/src/sql/mod.rs`,
`Statement::CreateIndex` → `create_ordered_index_with_desc`), while validation runs later in
`crates/rizzdb-txn/src/build.rs`. Two confirmed consequences on row and column storage:

- A duplicate of a pre-existing row inserted within a few milliseconds of the acknowledged DDL
  commits (`INSERT INTO t VALUES (1,1); CREATE UNIQUE INDEX ...; INSERT INTO t VALUES (2,1)` →
  both rows stored).
- When validation finds duplicates (pre-existing or raced in), the index is dropped in the
  background: the client was told success, `pg_indexes` no longer lists the index, and every later
  duplicate is accepted. PostgreSQL returns `23505` from the `CREATE UNIQUE INDEX` statement.

When this closes, a successful SQL `CREATE UNIQUE INDEX` means the index is validated and enforcing
from the next statement on, and a failed validation is reported as `23505` by the statement itself
(embedded `Connection` and `pgwire`). Reproducer: `docs/reviews/2026-12-12-claude/unique_index_backfill.py`
and the `CREATE UNIQUE INDEX` scenario in `iso_constraints.py`.
