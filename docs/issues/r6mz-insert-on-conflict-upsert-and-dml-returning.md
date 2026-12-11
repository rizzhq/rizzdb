---
id: ISS-r6mz
title: "INSERT ON CONFLICT (UPSERT) and DML RETURNING clauses"
status: planned
priority: P1
milestone: MS-0020
depends: []
created: 2026-12-11
---

# ISS-r6mz — INSERT ON CONFLICT (UPSERT) and DML RETURNING clauses

## Goal

Idempotent upserts (`INSERT ... ON CONFLICT (...) DO NOTHING | DO UPDATE SET ...`) and
`RETURNING` clauses on `INSERT`, `UPDATE`, and `DELETE` are standard idioms in PostgreSQL backends
and ORMs (Prisma, Drizzle, SQLAlchemy, Diesel). Support both in `rizzdb-sql`, `rizzdb-query`, and
`rizzdb-server` over pgwire Extended Query.
