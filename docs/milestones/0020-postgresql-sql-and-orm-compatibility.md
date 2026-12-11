---
id: MS-0020
title: "PostgreSQL core SQL, poolers, and ORM compatibility"
status: planned
created: 2026-12-11
---

# MS-0020 — PostgreSQL core SQL, poolers, and ORM compatibility

## Goal

Close the core SQL, wire-protocol, bulk-ingest, and catalog gaps blocking real cloud applications
and PostgreSQL ORMs (Prisma, Drizzle, SQLAlchemy, Diesel, `sqlx`) from adopting `rizzdb-server` as
a drop-in single-node PostgreSQL replacement ([positioning](../positioning.md),
[2026-12-11-claude.md](../reviews/2026-12-11-claude.md)), and prove compatibility by running real
ORM and PostgreSQL-backed software test suites against live `rizzdb-server`:

- Streaming pgwire result sets and connection-pooler compatibility (`SET`, `SHOW`, `RESET ALL`,
  `DISCARD ALL`, `DEALLOCATE`) (`ISS-2wpb`);
- `COPY FROM STDIN` bulk ingest over pgwire (`ISS-e62k`);
- `INSERT ... ON CONFLICT` (UPSERT) and `RETURNING` clauses on DML (`ISS-r6mz`);
- `FOREIGN KEY` constraints and referential actions (`ISS-47m6`);
- `DECIMAL` arithmetic, implicit numeric coercion, `||`/`%`, and core scalar/date functions
  (`ISS-ts8q`);
- `INSERT ... SELECT`, arbitrary `VALUES` expressions, column `DEFAULT`/`CHECK`, SQL `SAVEPOINT` /
  `RELEASE` / `ROLLBACK TO`, and embedded `BEGIN`/`COMMIT`/`ROLLBACK` (`ISS-fwmy`);
- `pg_catalog` and `information_schema` introspection for ORMs and migration tools (`ISS-c4ve`);
- Real-world ORM & PostgreSQL software compatibility suite verifying cloned/upstream ORM and PG app
  test suites directly against `rizzdb-server` (`ISS-gfb5`).

Advanced analytical SQL (`RIGHT`/`FULL` joins, correlated/`EXISTS` subqueries, `VIEW`, set
operations, `WITH RECURSIVE`, and window functions) is split into `MS-0023`.

Exit criteria and a protocol are set with the user before the milestone becomes active.
